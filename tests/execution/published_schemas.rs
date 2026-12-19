//! Every HTTP exchange the execution tests make is checked against the
//! published protocol specs in `resources/platform-protocol-specs`
//! (durable-workflow/.github issue 823, item 2).
//!
//! [`checked`] wraps a router so that each request body is validated against
//! its operation's `requestBody` schema, and each response against the schema
//! the spec publishes for its route, method and status, including declared
//! response headers. An exchange the specs do not describe (an unpublished
//! route or method, an undeclared status or media type) fails the same way as
//! a body that breaks its schema, unless [`ALLOWANCES`] lists it with a reason.
//!
//! The validator implements the JSON Schema and OpenAPI keywords the specs
//! use and panics on any other keyword, so a constraint is never skipped
//! silently. It reads the YAML documents through `yaml_subset`.
//!
//! - A test that sends a request the spec forbids on purpose, to exercise a
//!   refusal, marks that one request with [`UNCHECKED_REQUEST_HEADER`] (the
//!   value says why). Its response is still checked.
//! - `DW_TEST_SCHEMA_REPORT=<file>` records every finding there as a JSON line
//!   instead of failing, for triage.
//! - When the whole `execution` binary runs (no test filter), the process
//!   fails at exit if an allowance matched nothing, so the list only shrinks.

use super::*;
use axum::{
    http::{HeaderMap, header},
    middleware::Next,
    response::Response,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock},
};

pub(crate) const SPEC_DIR: &str = "resources/platform-protocol-specs";

/// Catalog artifacts the specs refer to that the workflow repository owns and
/// this checkout does not carry. The docs site checks those references; here a
/// value at such a reference is not checked, and no other reference may be
/// left unresolved.
const FOREIGN_ARTIFACTS: [&str; 3] =
    ["local-activity-runtime.schema.json", "repair-actionability-objects.schema.json", "history-export-bundle.schema.json"];

/// The OpenAPI documents whose paths the server serves, under `servers: /api`.
const OPENAPI_DOCUMENTS: [&str; 3] =
    ["control-plane-api.openapi.yaml", "worker-protocol-api.openapi.yaml", "external-payload-transport.openapi.yaml"];

/// A test sets this request header, with a reason, to send a request body
/// its operation's schema refuses. The header is removed before the server
/// sees the request.
pub(crate) const UNCHECKED_REQUEST_HEADER: &str = "x-test-unchecked-request";

/// The keywords the validator implements. A schema that uses any other
/// keyword fails, so a constraint is never ignored silently.
const KEYWORDS: [&str; 33] = [
    "type", "nullable", "const", "enum", "pattern", "minLength", "maxLength", "format", "minimum", "maximum",
    "minItems", "maxItems", "uniqueItems", "items", "prefixItems", "required", "properties", "additionalProperties",
    "minProperties", "maxProperties", "propertyNames", "allOf", "anyOf", "oneOf", "not", "if", "then", "else", "$ref",
    // Annotations, which constrain nothing.
    "description", "title", "default", "discriminator",
];

/// Annotations allowed only where the specs use them.
const CONTENT_ANNOTATIONS: [&str; 2] = ["contentMediaType", "contentEncoding"];
const ROOT_KEYWORDS: [&str; 3] = ["$schema", "$id", "$defs"];

/// One kind of difference between an exchange and the specs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// No spec publishes the route and method.
    Unpublished,
    /// The operation does not declare the response status.
    Status,
    /// The response breaks its schema, headers or media type.
    Response,
    /// The request body breaks its operation's schema.
    Request,
}

/// An exchange the specs do not describe, accepted for a stated reason.
pub(crate) struct Allowance {
    /// `*` for any method.
    pub method: &'static str,
    /// A served path such as `/api/workflows/{}/runs/{}`, where `{}` matches
    /// one segment and a trailing `*` any rest, a spec route template, or `*`.
    pub route: &'static str,
    /// The response status, or 0 for any.
    pub status: u16,
    pub kind: Kind,
    /// A text every finding it accepts contains, where `…` stands for any
    /// text (empty for any finding).
    pub detail: &'static str,
    pub reason: &'static str,
}

/// Accepted differences. Each entry needs a reason; an entry that no exchange
/// uses in a whole run fails that run.
pub(crate) const ALLOWANCES: &[Allowance] = &[
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/", status: 0, detail: "", reason: "deliberately unrouted path; the test checks the refusal" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/activities", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/activities", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/activities/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/deployments/*", status: 0, detail: "", reason: "tests send deployment names (queue/build) with an unencoded slash, which only Native's catch-all route accepts; the spec's {name} is one segment" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/deployments/*", status: 0, detail: "", reason: "tests send deployment names (queue/build) with an unencoded slash, which only Native's catch-all route accepts; the spec's {name} is one segment" },
    Allowance { kind: Kind::Unpublished, method: "DELETE", route: "/api/namespaces/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/namespaces/{}/retention-plan", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/namespaces/{}/retention-plan/apply", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/service-catalog/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/service-catalog/{}/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/system/external-payload-backup-hold", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/system/external-payload-backup-hold/acquire", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/system/external-payload-backup-hold/release", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/system/external-payload-backup-hold/renew", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/system/external-payload-cleanup", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/system/external-payload-cleanup/pass", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/system/operator-dashboard", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/system/operator-dashboard/bounded", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/system/operator-dashboard/bounded/workflow-types", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/system/prometheus-metrics", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/task-queues/{}/priority-fairness", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/worker/activity-tasks/offers", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/worker/nothing-here", status: 0, detail: "", reason: "deliberately unrouted path; the test checks the refusal" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/worker/query-tasks/offers", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/worker/update-validation-tasks/offers", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/worker/workflow-tasks/offers", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/worker/workflow-tasks/poll", status: 405, detail: "", reason: "deliberate wrong-method request; the test checks the 405 answer" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/", status: 0, detail: "", reason: "deliberately unrouted path; the test checks the refusal" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/workflows/import/waterline-v1", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/message-streams/{}/messages", status: 405, detail: "", reason: "deliberate wrong-method request; the test checks the 405 answer" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/nexus-operations", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/runs/{}/activities", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/runs/{}/nexus-operations", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/runs/{}/streams", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/runs/{}/streams/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/workflows/{}/runs/{}/streams/{}/close", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/runs/{}/streams/{}/items", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/workflows/{}/runs/{}/streams/{}/items", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/runs/{}/updates/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "POST", route: "/api/workflows/{}/signal-with-start/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/api/workflows/{}/updates/{}", status: 0, detail: "", reason: "served by Native but not published in any spec" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/assets/index-F1xture.js", status: 0, detail: "", reason: "deliberately unrouted path; the test checks the refusal" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/metrics", status: 0, detail: "", reason: "Prometheus text exposition for scrapers, not a JSON protocol route" },
    Allowance { kind: Kind::Unpublished, method: "*", route: "/ops/*", status: 0, detail: "", reason: "Waterline UI pages, assets and cookie session under its configurable mount; not part of the published HTTP protocol" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/private-path", status: 0, detail: "", reason: "deliberately unrouted path; the test checks the refusal" },
    Allowance { kind: Kind::Unpublished, method: "*", route: "/waterline*", status: 0, detail: "", reason: "Waterline UI pages, assets and cookie session under its configurable mount; not part of the published HTTP protocol" },
    Allowance { kind: Kind::Unpublished, method: "GET", route: "/workflows", status: 0, detail: "", reason: "deliberately unrouted path; the test checks the refusal" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 200, detail: "", reason: "Native answers 200 with a JSON body where the spec declares 202 or 204 in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 207, detail: "", reason: "partial-success pass answers undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 400, detail: "", reason: "malformed-request refusals undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 401, detail: "", reason: "authentication refusals, undeclared on most operations in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 403, detail: "", reason: "role and namespace refusals, undeclared on most operations in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 404, detail: "", reason: "not-found answers undeclared on many operations in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 409, detail: "", reason: "conflict refusals undeclared on many operations in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 410, detail: "", reason: "gone answers undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 412, detail: "", reason: "worker-session precondition refusals undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 413, detail: "", reason: "payload-limit refusals undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 415, detail: "", reason: "unsupported media type refusals undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 422, detail: "", reason: "validation refusals undeclared on many operations in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 424, detail: "", reason: "external storage dependency failures undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 429, detail: "", reason: "rate and capacity refusals undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 500, detail: "", reason: "internal errors undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 501, detail: "", reason: "not-implemented answers undeclared in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 503, detail: "", reason: "storage admission and backend unavailability undeclared on many operations in the specs" },
    Allowance { kind: Kind::Status, method: "*", route: "*", status: 504, detail: "", reason: "query and update wait timeouts undeclared in the specs" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 403, detail: "/reason: … is not \"external_payload_unauthorized\"", reason: "triage pending: /reason: \"forbidden\" is not \"external_payload_unauthorized\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 403, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"forbidden\" is not one of [\"external_payload_not_found\",\"external_payload_expired\",\"external_payload_unauthorized\",\"external_payload_unavaila" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 403, detail: "/retryable: required, but missing", reason: "triage pending: /retryable: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 403, detail: "/schema: required, but missing", reason: "triage pending: /schema: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 403, detail: "/status: required, but missing", reason: "triage pending: /status: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 404, detail: "/reason: … is not \"external_payload_not_found\"", reason: "triage pending: /reason: \"namespace_not_found\" is not \"external_payload_not_found\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 404, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"namespace_not_found\" is not one of [\"external_payload_not_found\",\"external_payload_expired\",\"external_payload_unauthorized\",\"external_payloa" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 404, detail: "/retryable: required, but missing", reason: "triage pending: /retryable: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 404, detail: "/schema: required, but missing", reason: "triage pending: /schema: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 404, detail: "/status: required, but missing", reason: "triage pending: /status: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 422, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"development_payload_completion_upload_unqualified\" is not one of [\"external_payload_not_found\",\"external_payload_expired\",\"external_payload_" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 429, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"external_payload_completion_budget_exhausted\" is not one of [\"external_payload_namespace_bytes_exhausted\",\"external_payload_namespace_object" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 503, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"storage_pressure\" is not one of [\"external_payload_not_found\",\"external_payload_expired\",\"external_payload_unauthorized\",\"external_payload_u" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 503, detail: "/schema: required, but missing", reason: "triage pending: /schema: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/external-payloads/v1", status: 503, detail: "/status: required, but missing", reason: "triage pending: /status: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/external-payloads/v1/{referenceId}", status: 200, detail: "header Cache-Control: … is not \"immutable, max-age=60, private\"", reason: "triage pending: header Cache-Control: \"private, max-age=60, immutable\" is not \"immutable, max-age=60, private\"" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/external-payloads/v1/{referenceId}", status: 403, detail: "/reason: … is not \"external_payload_unauthorized\"", reason: "triage pending: /reason: \"forbidden\" is not \"external_payload_unauthorized\"" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/external-payloads/v1/{referenceId}", status: 403, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"forbidden\" is not one of [\"external_payload_not_found\",\"external_payload_expired\",\"external_payload_unauthorized\",\"external_payload_unavaila" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/external-payloads/v1/{referenceId}", status: 403, detail: "/retryable: required, but missing", reason: "triage pending: /retryable: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/external-payloads/v1/{referenceId}", status: 403, detail: "/schema: required, but missing", reason: "triage pending: /schema: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/external-payloads/v1/{referenceId}", status: 403, detail: "/status: required, but missing", reason: "triage pending: /status: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/schedules", status: 403, detail: "/errors: required, but missing", reason: "triage pending: /errors: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/schedules", status: 403, detail: "/field: required, but missing", reason: "triage pending: /field: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/schedules", status: 403, detail: "/last_safe_cursor: required, but missing", reason: "triage pending: /last_safe_cursor: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/schedules", status: 403, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"forbidden\" is not one of [\"validation_failed\",\"unsupported_schedule_list_filter\",\"invalid_schedule_visibility_query\",\"unsupported_schedule_v" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/schedules", status: 403, detail: "/validation_errors: required, but missing", reason: "triage pending: /validation_errors: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/condition_wait_occurrence_identity: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/condition_wait_occurrence_identity: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/workflow_memo_updates/continue_as_new: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/workflow_memo_updates/continue_as_new: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/workflow_memo_updates/external_payloads: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/workflow_memo_updates/external_payloads: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/workflow_memo_updates/history: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/workflow_memo_updates/history: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/workflow_memo_updates/idempotency: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/workflow_memo_updates/idempotency: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/workflow_memo_updates/merge: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/workflow_memo_updates/merge: required, but missing" },
    Allowance { kind: Kind::Response, method: "*", route: "/api/worker/*", status: 0, detail: "/server_capabilities/workflow_task_poll_request_idempotency: required, but missing", reason: "triage pending: /server_capabilities: matches no oneOf branch (closest 0 of 2): /server_capabilities/workflow_task_poll_request_idempotency: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/activity-tasks/poll", status: 200, detail: "/poll_status: … is not one of", reason: "triage pending: : matches no oneOf branch (closest 1 of 3): /poll_status: \"stale_worker_registration\" is not one of [\"timeout\",\"empty\",\"task_queue_changed\"]" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/claim_admitted: required, but missing", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /claim_admitted: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/message: … is not \"workflow_poll_normalization_pending\"", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /message: \"Database runtime credential authentication is temporarily unavailable. Retry the request.\" is n" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/poll_request_id: required, but missing", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /poll_request_id: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/poll_status: required, but missing", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /poll_status: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/reason: … is not \"workflow_poll_normalization_pending\"", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /reason: \"backend_unavailable\" is not \"workflow_poll_normalization_pending\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/retry_same_poll_request_id: required, but missing", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /retry_same_poll_request_id: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/heartbeat", status: 503, detail: "/task: required, but missing", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /task: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/register", status: 201, detail: "/capability_manifest/local_activities: required, but missing", reason: "triage pending: /capability_manifest/local_activities: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/register", status: 201, detail: "/capability_manifest/staged_workflow_patches/supported_patch_ids: not allowed", reason: "triage pending: /capability_manifest/staged_workflow_patches/supported_patch_ids: not allowed" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/register", status: 201, detail: "/capability_manifest/sticky_execution: required, but missing", reason: "triage pending: /capability_manifest/sticky_execution: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/register", status: 201, detail: "/capability_manifest/worker_sessions: required, but missing", reason: "triage pending: /capability_manifest/worker_sessions: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/register", status: 201, detail: "/protocol_version: … is not \"1.20\"", reason: "triage pending: /protocol_version: \"1.24\" is not \"1.20\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/register", status: 201, detail: "header X-Durable-Workflow-Protocol-Version: … is not \"1.20\"", reason: "triage pending: header X-Durable-Workflow-Protocol-Version: \"1.24\" is not \"1.20\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/poll", status: 200, detail: "/poll_status: … is not one of", reason: "triage pending: : matches no oneOf branch (closest 1 of 2): /poll_status: \"leased\" is not one of [\"timeout\",\"empty\",\"task_queue_changed\"]" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/poll", status: 200, detail: "/task: … is not null", reason: "triage pending: : matches no oneOf branch (closest 1 of 2): /task: {\"task_kind\":\"update_validation\",\"update_validation_task_id\":\"01MA7YR4VJAWG9GF1FRAGQ3KVR\",\"update_v" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/approve", status: 409, detail: "/error: required, but missing", reason: "triage pending: /error: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/approve", status: 409, detail: "/outcome: required, but missing", reason: "triage pending: /outcome: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/approve", status: 409, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"lease_credential_mismatch\" is not one of [\"update_validation_task_not_found\",\"duplicate_update_validation_completion\",\"update_validation_tas" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/approve", status: 409, detail: "/status: required, but missing", reason: "triage pending: /status: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/approve", status: 409, detail: "/update_id: required, but missing", reason: "triage pending: /update_id: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/approve", status: 409, detail: "/update_validation_task_id: required, but missing", reason: "triage pending: /update_validation_task_id: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 200, detail: "/outcome: … is not one of", reason: "triage pending: /outcome: \"released\" is not one of [\"approved\",\"rejected\",\"failed\"]" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 409, detail: "/error: required, but missing", reason: "triage pending: /error: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 409, detail: "/outcome: required, but missing", reason: "triage pending: /outcome: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 409, detail: "/reason: … is not one of", reason: "triage pending: /reason: \"lease_credential_mismatch\" is not one of [\"update_validation_task_not_found\",\"duplicate_update_validation_completion\",\"update_validation_tas" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 409, detail: "/status: required, but missing", reason: "triage pending: /status: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 409, detail: "/update_id: required, but missing", reason: "triage pending: /update_id: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 409, detail: "/update_validation_task_id: required, but missing", reason: "triage pending: /update_validation_task_id: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 200, detail: "/poll_status: … is not one of", reason: "triage pending: : matches no oneOf branch (closest 1 of 3): /poll_status: \"leased\" is not one of [\"timeout\",\"empty\",\"task_queue_changed\"]" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 200, detail: "/task: … is not null", reason: "triage pending: : matches no oneOf branch (closest 1 of 3): /task: {\"task_kind\":\"update_validation\",\"update_validation_task_id\":\"01MA7YPB9BGVKZMG469VFXGHVK\",\"update_v" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 409, detail: "/error: required, but missing", reason: "triage pending: : matches no oneOf branch (closest 2 of 3): /error: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 409, detail: "/poll_status: required, but missing", reason: "triage pending: : matches no oneOf branch (closest 2 of 3): /poll_status: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 409, detail: "/poll_status: … is not \"unsupported\"", reason: "triage pending: : matches no oneOf branch (closest 2 of 3): /poll_status: \"draining\" is not \"unsupported\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 409, detail: "/reason: … is not \"update_validation_capability_not_advertised\"", reason: "triage pending: : matches no oneOf branch (closest 2 of 3): /reason: \"stale_worker_registration\" is not \"update_validation_capability_not_advertised\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 409, detail: "/task: required, but missing", reason: "triage pending: : matches no oneOf branch (closest 2 of 3): /task: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 503, detail: "/message: … is not \"workflow_poll_normalization_pending\"", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /message: \"Storage admission is paused. Wait for the operator to restore capacity.\" is not \"workflow_poll_" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 503, detail: "/poll_status: … is not \"workflow_poll_normalization_pending\"", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /poll_status: \"storage_pressure\" is not \"workflow_poll_normalization_pending\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 503, detail: "/reason: … is not \"workflow_poll_normalization_pending\"", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /reason: \"storage_pressure\" is not \"workflow_poll_normalization_pending\"" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 503, detail: "/request_admitted: not allowed", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /request_admitted: not allowed" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 503, detail: "/retry_after_seconds: … is not 1", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /retry_after_seconds: 5 is not 1" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 503, detail: "/storage_state: not allowed", reason: "triage pending: : matches no anyOf branch (closest 2 of 4): /storage_state: not allowed" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows", status: 409, detail: "/message: … is not string", reason: "triage pending: /message: null is not string" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/import/embedded-v2", status: 422, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/import/history", status: 422, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/workflows/{workflowId}/message-streams/{streamName}", status: 404, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/message-streams/{streamName}/messages", status: 404, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/message-streams/{streamName}/messages", status: 409, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/message-streams/{streamName}/messages", status: 409, detail: "/operation: … is not object or null", reason: "triage pending: /operation: \"message_stream_append\" is not object or null" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/repair", status: 409, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "GET", route: "/api/workflows/{workflowId}/runs/{runId}/history/export", status: 200, detail: ": matches 2 oneOf branches, not exactly one", reason: "triage pending: : matches 2 oneOf branches, not exactly one" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/runs/{runId}/request-cancellation", status: 409, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/runs/{runId}/{command}", status: 409, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/runs/{runId}/{command}/{name}", status: 409, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/signal/{signalName}", status: 422, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/update/{updateName}", status: 404, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Response, method: "POST", route: "/api/workflows/{workflowId}/update/{updateName}", status: 422, detail: "/message: required, but missing", reason: "triage pending: /message: required, but missing" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/cluster/info", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/external-payloads/v1", status: 0, detail: "", reason: "triage pending: the request media type \"…\" is not declared" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/namespaces", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/runtime-credentials", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "DELETE", route: "/api/schedules/{scheduleId}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/schedules/{scheduleId}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/system/activity-timeouts/pass", status: 0, detail: "", reason: "triage pending: request : [] is not object / the request body is not JSON: EOF while parsing an object at line 1 column 1" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/system/metrics", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/system/operator-metrics", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/system/retention/pass", status: 0, detail: "", reason: "triage pending: request : [] is not object" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/task-queues", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/task-queues/{taskQueue}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/task-queues/{taskQueue}/activity-dispatch", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/task-queues/{taskQueue}/activity-dispatch/{action}", status: 0, detail: "", reason: "triage pending: request /reason: \"rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr / request /reason: [\"…\",\"…\"] is not string or null" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/activity-tasks/poll", status: 0, detail: "", reason: "triage pending: request /task_queue: required, but missing / request /timeout_seconds: \"…\" is not integer or null / request /timeout_seconds: -1 is below 0" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/activity-tasks/{taskId}/complete", status: 0, detail: "", reason: "triage pending: request /activity_attempt_id: required, but missing / request /workflow_poll/poll_request_id: \"…\" does not match [^	-
    -​‎    　﻿] / request /workflow_poll/poll_request_id: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/activity-tasks/{taskId}/continuation/complete", status: 0, detail: "", reason: "triage pending: request /continuation: matches no oneOf branch (closest 0 of 2): /continuation/c / request /continuation: matches no oneOf branch (closest 0 of 2): /continuation/v / request /continuation: matches no oneOf branch (closest 0 of 2): /continuation/v" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/activity-tasks/{taskId}/fail", status: 0, detail: "", reason: "triage pending: request /worker_id: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/activity-tasks/{taskId}/renew-lease", status: 0, detail: "", reason: "triage pending: request /activity_attempt_id: 5 is not string / request /activity_attempt_id: required, but missing / request /lease_owner: [\"…\"] is not string" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/heartbeat", status: 0, detail: "", reason: "triage pending: request /worker_id: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/query-tasks/poll", status: 0, detail: "", reason: "triage pending: request /task_queues: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/query-tasks/{queryTaskId}/complete", status: 0, detail: "", reason: "triage pending: the request body is not JSON: recursion limit exceeded at line 1 column 1937" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/register", status: 0, detail: "", reason: "triage pending: request /capabilities/0: {\"…\":{\"…\":true,\"…\":1,\"…\":[\"…\",\"…\"]}} is not string / request /capabilities/0: {\"…\":{\"…\":true,\"…\":1,\"…\":[\"…\"]}} is not string / request /capability_manifest/local_activities/extra: not allowed" },
    Allowance { kind: Kind::Request, method: "DELETE", route: "/api/worker/registrations/{workerId}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/sessions", status: 0, detail: "", reason: "triage pending: request /lease_seconds: \"…\" is not integer / request /lease_seconds: 86401 is above 86400 / request /lease_seconds: 9223372036854776000 is above 86400" },
    Allowance { kind: Kind::Request, method: "DELETE", route: "/api/worker/sessions/{sessionId}", status: 0, detail: "", reason: "triage pending: request /registration_token: \"…\" does not match ^[a-f0-9]{32}$ / the request body is required, but none was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/sessions/{sessionId}/heartbeat", status: 0, detail: "", reason: "triage pending: request /lease_seconds: 86401 is above 86400 / request /lease_seconds: 9223372036854776000 is above 86400" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/update-validation-tasks/{taskId}/reject", status: 0, detail: "", reason: "triage pending: request /failure: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/poll", status: 0, detail: "", reason: "triage pending: request /accept_history_encoding: \"…\" is longer than 64 / request /accept_history_encoding: 5 is not string or null / request /history_page_size: 0 is below 1" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/cancellation-scopes/checkpoint", status: 0, detail: "", reason: "triage pending: request /checkpoint_id: required, but missing / request /start_sequence: 0 is below 1 / the request body is not JSON: recursion limit exceeded at line 1 column 2001" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/cancellation-scopes/deliver", status: 0, detail: "", reason: "triage pending: request /call_kind: required, but missing / request /lease_owner: required, but missing / request /request_id: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/cancellation-scopes/prepare", status: 0, detail: "", reason: "triage pending: request /call_kind: required, but missing / request /lease_owner: required, but missing / request /request_id: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/complete", status: 0, detail: "", reason: "triage pending: request /activity_poll/poll_request_id: \"…\" does not match [^	-
    -​‎    　﻿] / request /activity_poll/poll_request_id: required, but missing / request /activity_poll/timeout_seconds: 61 is above 60" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/fail", status: 0, detail: "", reason: "triage pending: request : matches no anyOf branch (closest 0 of 3): /worker_id: required, but mi" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/heartbeat", status: 0, detail: "", reason: "triage pending: request /workflow_task_attempt: 0 is below 1" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/history", status: 0, detail: "", reason: "triage pending: request /history_page_size: \"…\" is not integer or null / request /history_page_size: 0 is below 1 / request /next_history_page_token: null is not string" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/local-activities/checkpoint", status: 0, detail: "", reason: "triage pending: request /commands/0/activity_type: required, but missing / request /commands/0/attempts: required, but missing / request /commands/0/message: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/local-activities/checkpoint-group", status: 0, detail: "", reason: "triage pending: request /checkpoint_id: required, but missing / request /commands: required, but missing / request /lease_owner: 7 is not string" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/worker/workflow-tasks/{taskId}/local-activities/prepare", status: 0, detail: "", reason: "triage pending: request /descriptor/retry_policy/backoff_seconds: required, but missing / request /descriptor/retry_policy/mode: required, but missing / request /descriptor/type: \"…\" is not \"…\"" },
    Allowance { kind: Kind::Request, method: "DELETE", route: "/api/workers/{workerId}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/workflows", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/workflows", status: 0, detail: "", reason: "triage pending: request : \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx / the request body is not JSON: EOF while parsing an object at line 1 column 1 / the request body is not JSON: control character (\\u0000-\\u001F) found while pars" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/workflows/{workflowId}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/workflows/{workflowId}/message-streams/{streamName}/messages", status: 0, detail: "", reason: "triage pending: request /message_id: \"…\" does not match ^[A-Za-z0-9._:-]{1,191}$ / request /message_id: 7 is not string / request /message_id: required, but missing" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/workflows/{workflowId}/query/{queryName}", status: 0, detail: "", reason: "triage pending: request : [] is not object" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/workflows/{workflowId}/repair", status: 0, detail: "", reason: "triage pending: request : [] is not object" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/workflows/{workflowId}/runs/{runId}", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "GET", route: "/api/workflows/{workflowId}/runs/{runId}/history", status: 0, detail: "", reason: "triage pending: the operation declares no request body, but one was sent" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/workflows/{workflowId}/runs/{runId}/request-cancellation", status: 0, detail: "", reason: "triage pending: request /cleanup_timeout_seconds: -1 is below 1 / request /cleanup_timeout_seconds: 0 is below 1 / request /cleanup_timeout_seconds: 1.5 is not integer or null" },
    Allowance { kind: Kind::Request, method: "POST", route: "/api/workflows/{workflowId}/signal/{signalName}", status: 0, detail: "", reason: "triage pending: request /arguments: {\"…\":\"…\",\"…\":\"…\"} is not array / request : [0] is not object / request : [1] is not object" },
];

pub(crate) struct Specs {
    documents: HashMap<String, Value>,
    routes: Vec<RouteTemplate>,
}

struct RouteTemplate {
    document: &'static str,
    template: String,
    segments: Vec<Option<String>>,
}

/// Options for one validation: objects whose undeclared members fail even
/// when `additionalProperties` is absent.
#[derive(Default)]
pub(crate) struct Strictness<'a> {
    pub file: &'a str,
    pub closed: &'a [&'a str],
}

impl Specs {
    pub(crate) fn get() -> &'static Specs {
        static SPECS: OnceLock<Specs> = OnceLock::new();
        SPECS.get_or_init(Specs::load)
    }

    fn load() -> Self {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(SPEC_DIR);
        let mut documents = HashMap::new();
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let text = std::fs::read_to_string(&path).unwrap();
            let document = if name.ends_with(".yaml") {
                yaml_subset::parse(&text, &name)
            } else if name.ends_with(".json") {
                serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}"))
            } else {
                continue;
            };
            documents.insert(name, document);
        }
        let mut routes = Vec::new();
        for document in OPENAPI_DOCUMENTS {
            let spec = &documents[document];
            assert_eq!(spec["servers"], json!([{"url": "/api"}]), "{document} is served under /api");
            for template in spec["paths"].as_object().unwrap().keys() {
                let segments = template
                    .trim_start_matches('/')
                    .split('/')
                    .map(|segment| (!(segment.starts_with('{') && segment.ends_with('}'))).then(|| segment.to_owned()))
                    .collect();
                routes.push(RouteTemplate { document, template: template.clone(), segments });
            }
        }
        Self { documents, routes }
    }

    pub(crate) fn document(&self, file: &str) -> &Value {
        self.documents.get(file).unwrap_or_else(|| panic!("{file} is not in {SPEC_DIR}"))
    }

    /// Resolves `reference` made from `file`: the document it lands in and the
    /// value there, or `None` for a foreign artifact.
    fn resolve<'a>(&'a self, file: &str, reference: &str) -> Option<(&'a str, &'a Value)> {
        let (target, pointer) = reference.split_once('#').unwrap_or((reference, ""));
        let target = if target.is_empty() { file } else { target.trim_start_matches("./") };
        let Some((name, document)) = self.documents.get_key_value(target) else {
            assert!(FOREIGN_ARTIFACTS.contains(&target), "{file} refers to {target}, which is not in {SPEC_DIR}");
            return None;
        };
        let resolved = document.pointer(pointer).unwrap_or_else(|| panic!("{file}: {reference} does not resolve"));
        Some((name.as_str(), resolved))
    }

    /// Follows `$ref` chains on an OpenAPI object (response, request body,
    /// header), returning the document it lands in.
    fn follow<'a>(&'a self, mut file: &'a str, mut object: &'a Value) -> Option<(&'a str, &'a Value)> {
        while let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            (file, object) = self.resolve(file, reference)?;
        }
        Some((file, object))
    }

    /// Every way `value` breaks `schema`, which sits in `file`.
    pub(crate) fn errors(&self, file: &str, schema: &Value, value: &Value) -> Vec<String> {
        self.errors_with(file, schema, value, &Strictness::default())
    }

    pub(crate) fn errors_with(&self, file: &str, schema: &Value, value: &Value, strictness: &Strictness) -> Vec<String> {
        let mut errors = Vec::new();
        let root = schema.get("$schema").is_some();
        self.check(file, schema, value, "", strictness, &mut errors, root);
        errors
    }

    #[allow(clippy::too_many_arguments)]
    fn check(&self, file: &str, schema: &Value, value: &Value, at: &str, strictness: &Strictness, errors: &mut Vec<String>, root: bool) {
        let schema = match schema {
            Value::Bool(true) => return,
            Value::Bool(false) => return errors.push(format!("{at}: no value is allowed")),
            Value::Object(schema) => schema,
            _ => panic!("{file}: the schema for {at} is not an object"),
        };
        for keyword in schema.keys() {
            let known = KEYWORDS.contains(&keyword.as_str())
                || CONTENT_ANNOTATIONS.contains(&keyword.as_str())
                || keyword.starts_with("x-")
                || (root && ROOT_KEYWORDS.contains(&keyword.as_str()));
            assert!(known, "{file}: the schema for {at} uses {keyword}, which this validator does not check");
        }
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            if let Some((target, resolved)) = self.resolve(file, reference) {
                let root = resolved.get("$schema").is_some();
                self.check(target, resolved, value, at, strictness, errors, root);
            }
        }
        let nullable = schema.get("nullable") == Some(&Value::Bool(true));
        if let Some(types) = schema.get("type") {
            let types: Vec<&str> = match types {
                Value::String(name) => vec![name.as_str()],
                Value::Array(names) => names.iter().map(|name| name.as_str().unwrap()).collect(),
                _ => panic!("{file}: the type at {at} is not a name"),
            };
            if !(nullable && value.is_null()) && !types.iter().any(|name| has_type(name, value)) {
                errors.push(format!("{at}: {} is not {}", short(value), types.join(" or ")));
                return;
            }
        }
        if let Some(expected) = schema.get("const").filter(|expected| !same(expected, value)) {
            errors.push(format!("{at}: {} is not {expected}", short(value)));
        }
        if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
            if !allowed.iter().any(|allowed| same(allowed, value)) && !(nullable && value.is_null()) {
                errors.push(format!("{at}: {} is not one of {}", short(value), Value::from(allowed.clone())));
            }
        }
        for (keyword, combine) in [("allOf", 0), ("anyOf", 1), ("oneOf", 2)] {
            let Some(branches) = schema.get(keyword) else { continue };
            let branches = branches.as_array().unwrap_or_else(|| panic!("{file}: {keyword} at {at} is not a list"));
            let outcomes: Vec<Vec<String>> = branches
                .iter()
                .map(|branch| {
                    let mut branch_errors = Vec::new();
                    self.check(file, branch, value, at, strictness, &mut branch_errors, false);
                    branch_errors
                })
                .collect();
            let passed = outcomes.iter().filter(|outcome| outcome.is_empty()).count();
            match combine {
                0 => errors.extend(outcomes.into_iter().flatten()),
                1 | 2 if passed == 0 => {
                    // Each error of the branch the value most likely meant,
                    // so that every finding names its exact member.
                    let (closest, branch_errors) = closest(at, &outcomes);
                    let count = outcomes.len();
                    errors.extend(branch_errors.iter().map(|error| {
                        format!("{at}: matches no {keyword} branch (closest {closest} of {count}): {error}")
                    }));
                }
                2 if passed > 1 => errors.push(format!("{at}: matches {passed} oneOf branches, not exactly one")),
                _ => {}
            }
        }
        if let Some(negated) = schema.get("not") {
            let mut negated_errors = Vec::new();
            self.check(file, negated, value, at, strictness, &mut negated_errors, false);
            if negated_errors.is_empty() {
                errors.push(format!("{at}: matches a schema it must not match"));
            }
        }
        if let Some(condition) = schema.get("if") {
            let mut condition_errors = Vec::new();
            self.check(file, condition, value, at, strictness, &mut condition_errors, false);
            let branch = if condition_errors.is_empty() { schema.get("then") } else { schema.get("else") };
            if let Some(branch) = branch {
                self.check(file, branch, value, at, strictness, errors, false);
            }
        }
        if let Value::String(text) = value {
            if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
                if !matches_pattern(pattern, text) {
                    errors.push(format!("{at}: {text:?} does not match {pattern}"));
                }
            }
            let length = text.chars().count() as u64;
            if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64).filter(|minimum| length < *minimum) {
                errors.push(format!("{at}: {} is shorter than {minimum}", short(value)));
            }
            if let Some(maximum) = schema.get("maxLength").and_then(Value::as_u64).filter(|maximum| length > *maximum) {
                errors.push(format!("{at}: {} is longer than {maximum}", short(value)));
            }
            match schema.get("format").and_then(Value::as_str) {
                None => {}
                Some("date-time") => {
                    if chrono::DateTime::parse_from_rfc3339(text).is_err() {
                        errors.push(format!("{at}: {text:?} is not an RFC 3339 date-time"));
                    }
                }
                Some(format) => panic!("{file}: the format {format} at {at} is not checked by this validator"),
            }
        }
        if let Value::Number(number) = value {
            let number = number.as_f64().unwrap();
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64).filter(|minimum| number < *minimum) {
                errors.push(format!("{at}: {number} is below {minimum}"));
            }
            if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64).filter(|maximum| number > *maximum) {
                errors.push(format!("{at}: {number} is above {maximum}"));
            }
        }
        if let Value::Array(items) = value {
            let count = items.len() as u64;
            if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64).filter(|minimum| count < *minimum) {
                errors.push(format!("{at}: has fewer than {minimum} items"));
            }
            if let Some(maximum) = schema.get("maxItems").and_then(Value::as_u64).filter(|maximum| count > *maximum) {
                errors.push(format!("{at}: has more than {maximum} items"));
            }
            if schema.get("uniqueItems") == Some(&Value::Bool(true))
                && items.iter().enumerate().any(|(index, item)| items[..index].iter().any(|earlier| same(earlier, item)))
            {
                errors.push(format!("{at}: items are not unique"));
            }
            let prefix = schema.get("prefixItems").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            for (index, item) in items.iter().enumerate() {
                let item_schema = prefix.get(index).or_else(|| schema.get("items"));
                if let Some(item_schema) = item_schema {
                    self.check(file, item_schema, item, &format!("{at}/{index}"), strictness, errors, false);
                }
            }
        }
        if let Value::Object(members) = value {
            for name in schema.get("required").and_then(Value::as_array).into_iter().flatten() {
                let name = name.as_str().unwrap();
                if !members.contains_key(name) {
                    errors.push(format!("{at}/{name}: required, but missing"));
                }
            }
            let count = members.len() as u64;
            if let Some(minimum) = schema.get("minProperties").and_then(Value::as_u64).filter(|minimum| count < *minimum) {
                errors.push(format!("{at}: has fewer than {minimum} members"));
            }
            if let Some(maximum) = schema.get("maxProperties").and_then(Value::as_u64).filter(|maximum| count > *maximum) {
                errors.push(format!("{at}: has more than {maximum} members"));
            }
            let declared = schema.get("properties").and_then(Value::as_object);
            let closed = file == strictness.file && strictness.closed.contains(&at) && schema.get("properties").is_some();
            for (name, member) in members {
                let path = format!("{at}/{}", name.replace('~', "~0").replace('/', "~1"));
                if let Some(names) = schema.get("propertyNames") {
                    self.check(file, names, &Value::String(name.clone()), &path, strictness, errors, false);
                }
                match (declared.and_then(|declared| declared.get(name)), schema.get("additionalProperties")) {
                    (Some(member_schema), _) => self.check(file, member_schema, member, &path, strictness, errors, false),
                    (None, Some(Value::Bool(false))) => errors.push(format!("{path}: not allowed")),
                    (None, Some(extra @ Value::Object(_))) => self.check(file, extra, member, &path, strictness, errors, false),
                    (None, _) if closed => errors.push(format!("{path}: served, but not declared in {file}")),
                    (None, _) => {}
                }
            }
        }
    }

    /// The route template, document and operation that serve `method` on
    /// `path` (without its query), most literal segments first.
    fn operation(&self, method: &str, path: &str) -> Option<(&RouteTemplate, &Value)> {
        let rest = path.strip_prefix("/api/")?;
        let segments: Vec<&str> = rest.split('/').collect();
        let mut best: Option<&RouteTemplate> = None;
        for route in &self.routes {
            if route.segments.len() != segments.len() {
                continue;
            }
            let matches = route.segments.iter().zip(&segments).all(|(template, served)| match template {
                Some(literal) => literal == served,
                None => !served.is_empty(),
            });
            if !matches {
                continue;
            }
            // As in OpenAPI path matching, a literal segment beats a template.
            let literal = |route: &RouteTemplate| route.segments.iter().map(Option::is_some).collect::<Vec<_>>();
            best = match best {
                Some(current) if literal(current) >= literal(route) => Some(current),
                _ => Some(route),
            };
        }
        let route = best?;
        let operation = self.documents[route.document]["paths"][&route.template].get(method)?;
        Some((route, operation))
    }

    /// Every difference between one exchange and the specs.
    pub(crate) fn findings(&self, exchange: &Exchange) -> (String, Vec<(Kind, String)>) {
        let method = exchange.method.to_ascii_lowercase();
        let Some((route, operation)) = self.operation(&method, exchange.path) else {
            return (exchange.path.to_owned(), vec![(Kind::Unpublished, "no spec publishes this route and method".into())]);
        };
        let document = route.document;
        let template = format!("/api{}", route.template);
        let mut findings = Vec::new();
        if exchange.check_request {
            findings.extend(self.request_findings(document, operation, exchange).into_iter().map(|detail| (Kind::Request, detail)));
        }
        let status = exchange.status.to_string();
        let class = format!("{}XX", exchange.status / 100);
        let responses = &operation["responses"];
        let Some(response) = responses.get(&status).or_else(|| responses.get(&class)).or_else(|| responses.get("default")) else {
            let declared: Vec<&String> = responses.as_object().map(|map| map.keys().collect()).unwrap_or_default();
            findings.push((Kind::Status, format!("status {status} is not declared (declared: {declared:?})")));
            return (template, findings);
        };
        let Some((file, response)) = self.follow(document, response) else { return (template, findings) };
        findings.extend(self.response_findings(file, response, exchange).into_iter().map(|detail| (Kind::Response, detail)));
        (template, findings)
    }

    fn request_findings(&self, document: &str, operation: &Value, exchange: &Exchange) -> Vec<String> {
        // The suite's request helper sends the JSON `null` for "no body".
        let body = exchange.request_body;
        let absent = body.iter().all(u8::is_ascii_whitespace) || body == b"null";
        let Some(request_body) = operation.get("requestBody") else {
            return if absent { vec![] } else { vec!["the operation declares no request body, but one was sent".into()] };
        };
        let Some((file, request_body)) = self.follow(document, request_body) else { return vec![] };
        if absent {
            return if request_body.get("required") == Some(&Value::Bool(true)) {
                vec!["the request body is required, but none was sent".into()]
            } else {
                vec![]
            };
        }
        let media = media_type(exchange.request_content_type);
        let Some(content) = request_body["content"].get(&media) else {
            return vec![format!("the request media type {media:?} is not declared")];
        };
        if !is_json(&media) {
            return vec![];
        }
        let value: Value = match serde_json::from_slice(body) {
            Ok(value) => value,
            Err(error) => return vec![format!("the request body is not JSON: {error}")],
        };
        match content.get("schema") {
            Some(schema) => self.errors(file, schema, &value).into_iter().map(|error| format!("request {error}")).collect(),
            None => vec![],
        }
    }

    fn response_findings(&self, file: &str, response: &Value, exchange: &Exchange) -> Vec<String> {
        let mut findings = Vec::new();
        for (name, header) in response.get("headers").and_then(Value::as_object).into_iter().flatten() {
            let Some((header_file, header)) = self.follow(file, header) else { continue };
            match exchange.response_headers.get(name.to_ascii_lowercase().as_str()).map(|value| value.to_str()) {
                None if header.get("required") == Some(&Value::Bool(true)) => {
                    findings.push(format!("header {name}: required, but missing"));
                }
                None => {}
                Some(Err(_)) => findings.push(format!("header {name}: not visible ASCII")),
                Some(Ok(text)) => {
                    let schema = &header["schema"];
                    let as_text = self.errors(header_file, schema, &Value::String(text.to_owned()));
                    let parsed = serde_json::from_str::<Value>(text).ok().map(|value| self.errors(header_file, schema, &value));
                    if !as_text.is_empty() && !parsed.is_some_and(|errors| errors.is_empty()) {
                        findings.extend(as_text.into_iter().map(|error| format!("header {name}{error}")));
                    }
                }
            }
        }
        let body = exchange.response_body;
        let content = response.get("content").and_then(Value::as_object);
        let media = media_type(exchange.response_content_type);
        match content {
            None if body.is_empty() => {}
            None => findings.push(format!("the response declares no body, but a {media:?} body was sent")),
            Some(_) if body.is_empty() => findings.push("the response declares a body, but none was sent".into()),
            Some(content) => match content.get(&media) {
                None => findings.push(format!(
                    "the response media type {media:?} is not declared (declared: {:?})",
                    content.keys().collect::<Vec<_>>()
                )),
                Some(declared) if is_json(&media) => match serde_json::from_slice::<Value>(body) {
                    Err(error) => findings.push(format!("the response body is not JSON: {error}")),
                    Ok(value) => {
                        if let Some(schema) = declared.get("schema") {
                            findings.extend(self.errors(file, schema, &value));
                        }
                    }
                },
                Some(_) => {}
            },
        }
        findings
    }
}

fn media_type(content_type: Option<&str>) -> String {
    content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn is_json(media: &str) -> bool {
    media == "application/json" || media.ends_with("+json")
}

fn has_type(name: &str, value: &Value) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "number" => value.is_number(),
        _ => panic!("unknown JSON Schema type {name}"),
    }
}

/// JSON Schema equality: numbers compare by value.
fn same(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(left, right)| same(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len() && left.iter().all(|(name, value)| right.get(name).is_some_and(|other| same(value, other)))
        }
        _ => left == right,
    }
}

fn short(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 120 { format!("{}…", text.chars().take(120).collect::<String>()) } else { text }
}

/// The branch a value most likely meant: one whose type it has, with the
/// fewest errors.
fn closest<'a>(at: &str, outcomes: &'a [Vec<String>]) -> (usize, &'a [String]) {
    let wrong_type = |errors: &[String]| {
        let [error] = errors else { return false };
        let types = ["object", "array", "string", "boolean", "null", "integer", "number"];
        error.starts_with(&format!("{at}: "))
            && error.rsplit_once(" is not ").is_some_and(|(_, named)| named.split(" or ").all(|name| types.contains(&name)))
    };
    outcomes
        .iter()
        .enumerate()
        .min_by_key(|(_, errors)| (wrong_type(errors), errors.len()))
        .map(|(index, errors)| (index, errors.as_slice()))
        .unwrap()
}

fn matches_pattern(pattern: &str, text: &str) -> bool {
    static PATTERNS: OnceLock<Mutex<HashMap<String, regex_lite::Regex>>> = OnceLock::new();
    let mut patterns = PATTERNS.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let regex = patterns
        .entry(pattern.to_owned())
        .or_insert_with(|| regex_lite::Regex::new(pattern).unwrap_or_else(|error| panic!("pattern {pattern}: {error}")));
    regex.is_match(text)
}

/// One request and its response, as the router saw them.
pub(crate) struct Exchange<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub request_content_type: Option<&'a str>,
    pub request_body: &'a [u8],
    pub check_request: bool,
    pub status: u16,
    pub response_headers: &'a HeaderMap,
    pub response_content_type: Option<&'a str>,
    pub response_body: &'a [u8],
}

/// `router` with every exchange checked against the published specs.
pub(crate) fn checked(router: Router) -> Router {
    router.layer(axum::middleware::from_fn(check_exchange))
}

/// The request body as the server read it.
#[derive(Default)]
struct RequestRecord {
    bytes: Vec<u8>,
    /// The server read the body to its end.
    complete: bool,
    /// Larger than [`RECORD_LIMIT`], so not kept.
    oversized: bool,
}

/// Request bytes read ahead of the server; past this, the body streams to
/// the server as it arrives, so payload-limit tests keep their timing.
const READ_AHEAD: usize = 64 * 1024;
const RECORD_LIMIT: usize = 16 * 1024 * 1024;

impl RequestRecord {
    fn push(&mut self, chunk: &[u8]) {
        if self.bytes.len() + chunk.len() > RECORD_LIMIT {
            self.oversized = true;
            self.bytes = Vec::new();
        }
        if !self.oversized {
            self.bytes.extend_from_slice(chunk);
        }
    }
}

/// Reads an in-memory body (one with an exact size) up to [`READ_AHEAD`],
/// and hands the server a body that yields the same frames and records the
/// rest as the server reads it. A streamed, stalled or very large upload
/// reaches the server exactly as it would without this check, polled only
/// when the server polls it.
fn recorded(mut body: Body) -> (Body, std::sync::Arc<Mutex<RequestRecord>>) {
    use futures_util::{FutureExt, StreamExt};
    use http_body_util::BodyExt;
    let record = std::sync::Arc::new(Mutex::new(RequestRecord::default()));
    let mut ahead: Vec<Result<bytes::Bytes, axum::Error>> = Vec::new();
    let mut read = 0;
    let mut ended = false;
    let in_memory = axum::body::HttpBody::size_hint(&body).exact().is_some();
    while in_memory && read <= READ_AHEAD {
        match body.frame().now_or_never() {
            Some(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    read += data.len();
                    record.lock().unwrap().push(&data);
                    ahead.push(Ok(data));
                }
            }
            Some(Some(Err(error))) => {
                ahead.push(Err(error));
                ended = true;
                break;
            }
            Some(None) => {
                record.lock().unwrap().complete = true;
                ended = true;
                break;
            }
            None => break,
        }
    }
    if ended && ahead.iter().all(Result::is_ok) {
        let bytes: Vec<u8> = ahead.into_iter().flat_map(|chunk| chunk.unwrap().to_vec()).collect();
        return (Body::from(bytes), record);
    }
    let tail = if ended {
        futures_util::stream::empty::<Result<bytes::Bytes, axum::Error>>().boxed()
    } else {
        let writer = record.clone();
        futures_util::stream::unfold((body.into_data_stream(), writer), |(mut rest, writer)| async move {
            match rest.next().await {
                Some(Ok(chunk)) => {
                    writer.lock().unwrap().push(&chunk);
                    Some((Ok(chunk), (rest, writer)))
                }
                Some(Err(error)) => Some((Err(error), (rest, writer))),
                None => {
                    writer.lock().unwrap().complete = true;
                    None
                }
            }
        })
        .boxed()
    };
    (Body::from_stream(futures_util::stream::iter(ahead).chain(tail)), record)
}

async fn check_exchange(request: Request<Body>, next: Next) -> Response {
    let (mut parts, body) = request.into_parts();
    let check_request = parts.headers.remove(UNCHECKED_REQUEST_HEADER).is_none();
    let method = parts.method.as_str().to_owned();
    let path = parts.uri.path().to_owned();
    let request_content_type = parts.headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).map(str::to_owned);
    let (body, record) = recorded(body);
    let response = next.run(Request::from_parts(parts, body)).await;
    let (parts, body) = response.into_parts();
    let response_body = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let failed = futures_util::stream::once(async move { Err::<bytes::Bytes, _>(error) });
            return Response::from_parts(parts, Body::from_stream(failed));
        }
    };
    let gzip = parts.headers.get(header::CONTENT_ENCODING).is_some_and(|encoding| encoding == "gzip");
    let decoded = if gzip && response_body.len() > 18 {
        miniz_oxide::inflate::decompress_to_vec(&response_body[10..response_body.len() - 8]).expect("a gzip member")
    } else {
        response_body.to_vec()
    };
    // A body the server did not read to its end (refused early, or too
    // large to keep) has no complete JSON to check.
    let record = std::mem::take(&mut *record.lock().unwrap());
    let exchange = Exchange {
        method: &method,
        path: &path,
        request_content_type: request_content_type.as_deref(),
        request_body: &record.bytes,
        check_request: check_request && record.complete && !record.oversized,
        status: parts.status.as_u16(),
        response_headers: &parts.headers,
        response_content_type: parts.headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        response_body: &decoded,
    };
    report(&exchange);
    Response::from_parts(parts, Body::from(response_body))
}

/// Records or fails on the findings for one exchange.
fn report(exchange: &Exchange) {
    audit_at_exit();
    let (route, findings) = Specs::get().findings(exchange);
    let mut failures = Vec::new();
    for (kind, detail) in findings {
        let allowance = ALLOWANCES.iter().position(|allowance| allowed(allowance, exchange, &route, kind, &detail));
        if let Some(index) = allowance {
            used().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(index);
        }
        if let Ok(file) = std::env::var("DW_TEST_SCHEMA_REPORT") {
            use std::io::Write;
            let record = json!({
                "test": std::thread::current().name().unwrap_or("?"),
                "method": exchange.method, "path": exchange.path, "route": route, "status": exchange.status,
                "kind": format!("{kind:?}"), "detail": detail, "allowance": allowance,
                "response": String::from_utf8_lossy(&exchange.response_body[..exchange.response_body.len().min(600)]),
            });
            static REPORT_FILE: Mutex<()> = Mutex::new(());
            let _guard = REPORT_FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut out = std::fs::OpenOptions::new().create(true).append(true).open(file).unwrap();
            out.write_all(format!("{record}\n").as_bytes()).unwrap();
            continue;
        }
        if allowance.is_none() {
            failures.push(format!("{kind:?}: {detail}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} {} ({route}) answered {} unlike the published specs in {SPEC_DIR}:\n{}\n\
         Fix the server or the spec; see tests/execution/published_schemas.rs.",
        exchange.method,
        exchange.path,
        exchange.status,
        failures.join("\n")
    );
}

fn allowed(allowance: &Allowance, exchange: &Exchange, route: &str, kind: Kind, detail: &str) -> bool {
    allowance.kind == kind
        && (allowance.method == "*" || allowance.method.eq_ignore_ascii_case(exchange.method))
        && (allowance.status == 0 || allowance.status == exchange.status)
        && (allowance.route == "*" || allowance.route == route || path_matches(allowance.route, exchange.path))
        && detail_matches(allowance.detail, detail)
}

/// Whether `detail` contains the parts of `pattern` between its `…`
/// wildcards, in order.
fn detail_matches(pattern: &str, detail: &str) -> bool {
    let mut rest = detail;
    for part in pattern.split('…') {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

/// Whether `path` matches `pattern`, where `{}` is one segment and a trailing
/// `*` any rest.
fn path_matches(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        return path.starts_with(prefix);
    }
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    pattern.len() == path.len() && pattern.iter().zip(&path).all(|(pattern, segment)| *pattern == "{}" || pattern == segment)
}

fn used() -> &'static Mutex<HashSet<usize>> {
    static USED: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    USED.get_or_init(Default::default)
}

/// Registers, once, the check that runs when the test process exits.
fn audit_at_exit() {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        extern "C" fn audit() {
            unused_allowances_fail_a_whole_run();
        }
        // SAFETY: `audit` is an `extern "C" fn()` that does not unwind.
        unsafe {
            libc::atexit(audit);
        }
    });
}

/// Whether this process runs every test of the binary: no name filter, no
/// `--exact`, `--skip` or `--ignored`.
fn whole_run() -> bool {
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--nocapture" | "--show-output" | "--quiet" | "-q" | "--include-ignored" | "--report-time" | "--ensure-time"
            | "--shuffle" | "--test" => {}
            "--test-threads" | "--color" | "--format" | "--logfile" | "--shuffle-seed" | "-Z" => {
                arguments.next();
            }
            flag if ["--test-threads=", "--color=", "--format=", "--logfile=", "--shuffle-seed="]
                .iter()
                .any(|prefix| flag.starts_with(prefix)) => {}
            _ => return false,
        }
    }
    true
}

fn unused_allowances_fail_a_whole_run() {
    if !whole_run() || std::env::var_os("DW_TEST_SCHEMA_REPORT").is_some() {
        return;
    }
    let used = used().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let unused: Vec<String> = ALLOWANCES
        .iter()
        .enumerate()
        .filter(|(index, _)| !used.contains(index))
        .map(|(_, allowance)| format!("  {} {} {} {:?} {:?}", allowance.method, allowance.route, allowance.status, allowance.kind, allowance.detail))
        .collect();
    if unused.is_empty() {
        return;
    }
    eprintln!(
        "published_schemas: these allowances in tests/execution/published_schemas.rs matched no exchange in a whole \
         run, so remove them (a test that failed early may also have skipped the exchange):\n{}",
        unused.join("\n")
    );
    // SAFETY: ends the process from an exit handler without running the
    // remaining handlers again.
    unsafe { libc::_exit(1) };
}

/// The validator refuses each kind of drift it is meant to catch.
#[test]
fn the_validator_refuses_drifted_values() {
    let specs = Specs::get();
    let schema = json!({
        "type": "object", "required": ["id"], "additionalProperties": false,
        "properties": {
            "id": {"type": "string", "pattern": "^[a-z]+$", "minLength": 2, "maxLength": 4},
            "count": {"type": "integer", "minimum": 0, "maximum": 3},
            "kind": {"enum": ["a", "b"]},
            "note": {"type": "string", "nullable": true},
            "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 2, "uniqueItems": true},
            "pair": {"type": "array", "prefixItems": [{"const": "x"}], "items": {"type": "integer"}},
            "when": {"type": "string", "format": "date-time"},
            "choice": {"oneOf": [{"type": "string"}, {"type": "integer"}, {"type": "number"}]},
            "any": {"anyOf": [{"type": "string"}, {"type": "boolean"}]},
            "both": {"allOf": [{"type": "object", "required": ["a"]}, {"type": "object", "required": ["b"]}]},
            "never": {"not": {"type": "string"}},
            "map": {"type": "object", "additionalProperties": {"type": "integer"}, "propertyNames": {"pattern": "^[a-z]+$"}, "maxProperties": 1},
            "gate": {"if": {"properties": {"on": {"const": true}}}, "then": {"required": ["level"]}},
            "linked": {"$ref": "#/components/schemas/JsonObject"},
        },
    });
    let file = "control-plane-api.openapi.yaml";
    assert!(specs.errors(file, &schema, &json!({"id": "ab", "note": null, "when": "2026-01-02T03:04:05.123456Z",
        "choice": "x", "map": {"a": 1}, "pair": ["x", 1, 2], "linked": {}})).is_empty());
    let cases: [(Value, &str); 21] = [
        (json!({}), "/id: required, but missing"),
        (json!({"id": 1}), "/id: 1 is not string"),
        (json!({"id": "a"}), "/id: \"a\" is shorter than 2"),
        (json!({"id": "abcde"}), "/id: \"abcde\" is longer than 4"),
        (json!({"id": "AB"}), "/id: \"AB\" does not match"),
        (json!({"id": "ab", "extra": 1}), "/extra: not allowed"),
        (json!({"id": "ab", "count": 4}), "/count: 4 is above 3"),
        (json!({"id": "ab", "count": -1}), "/count: -1 is below 0"),
        (json!({"id": "ab", "kind": "c"}), "/kind: \"c\" is not one of"),
        (json!({"id": "ab", "tags": []}), "/tags: has fewer than 1 items"),
        (json!({"id": "ab", "tags": ["a", "a"]}), "/tags: items are not unique"),
        (json!({"id": "ab", "tags": ["a", "b", "c"]}), "/tags: has more than 2 items"),
        (json!({"id": "ab", "pair": ["y"]}), "/pair/0: \"y\" is not \"x\""),
        (json!({"id": "ab", "when": "yesterday"}), "/when: \"yesterday\" is not an RFC 3339 date-time"),
        (json!({"id": "ab", "choice": 1}), "/choice: matches 2 oneOf branches"),
        (json!({"id": "ab", "any": 1}), "/any: matches no anyOf branch"),
        (json!({"id": "ab", "both": {"a": 1}}), "/both/b: required, but missing"),
        (json!({"id": "ab", "never": "x"}), "/never: matches a schema it must not match"),
        (json!({"id": "ab", "map": {"A": 1}}), "/map/A: \"A\" does not match"),
        (json!({"id": "ab", "gate": {"on": true}}), "/gate/level: required, but missing"),
        (json!({"id": "ab", "linked": []}), "/linked: [] is not object"),
    ];
    for (value, expected) in cases {
        let errors = specs.errors(file, &schema, &value);
        assert!(errors.iter().any(|error| error.starts_with(expected)), "{value}: expected {expected:?}, got {errors:?}");
    }
}

/// A keyword the validator does not implement fails instead of passing.
#[test]
#[should_panic(expected = "uses exclusiveMinimum, which this validator does not check")]
fn the_validator_refuses_an_unknown_keyword() {
    Specs::get().errors("control-plane-api.openapi.yaml", &json!({"exclusiveMinimum": 1}), &json!(2));
}

/// Every route and status the specs publish resolves, and so does every
/// schema they reach, so the hook can never meet an unreadable spec.
#[test]
fn every_published_operation_resolves() {
    let specs = Specs::get();
    let mut operations = 0;
    for route in &specs.routes {
        for (method, operation) in specs.document(route.document)["paths"][&route.template].as_object().unwrap() {
            if ["parameters", "summary", "description"].contains(&method.as_str()) {
                continue;
            }
            operations += 1;
            let path = format!("/api{}", route.template);
            let (found, _) = specs.operation(method, &path).unwrap_or_else(|| panic!("{method} {path} does not match itself"));
            assert_eq!(found.template, route.template, "{method} {path}");
            for response in operation["responses"].as_object().unwrap().values() {
                let Some((file, response)) = specs.follow(route.document, response) else { continue };
                for content in response.get("content").and_then(Value::as_object).into_iter().flat_map(|map| map.values()) {
                    if let Some(schema) = content.get("schema") {
                        // Any value: only resolution and keywords are checked.
                        specs.errors(file, schema, &json!({}));
                    }
                }
            }
        }
    }
    assert!(operations > 140, "{operations} operations");
}

/// Each allowance names a reason, and those for unpublished routes name
/// routes that no spec publishes.
#[test]
fn allowances_are_justified_and_still_unpublished() {
    let specs = Specs::get();
    for allowance in ALLOWANCES {
        assert!(allowance.reason.len() > 20, "{} {}: give a reason", allowance.method, allowance.route);
        if allowance.kind == Kind::Unpublished && allowance.method != "*" && !allowance.route.ends_with('*') {
            let path = allowance.route.replace("{}", "x");
            assert!(
                specs.operation(&allowance.method.to_ascii_lowercase(), &path).is_none(),
                "{} {} is published now; remove its allowance",
                allowance.method,
                allowance.route
            );
        }
    }
}
