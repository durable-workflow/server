//! Avro JSON ingress. Each admitted route family has its own default-off
//! startup switch and its own cluster discovery member:
//!
//! - `DW_AVRO_JSON_SIGNAL_INPUT_ENABLED`: the keyed current-run signal route.
//! - `DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED`: the selected-run signal
//!   route.
//! - `DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED`: `signal_input` on the
//!   signal-with-start route. The start `input` stays binary.
//! - `DW_AVRO_JSON_UPDATE_INPUT_ENABLED`: `input` on the two update routes,
//!   current-run and selected-run.
//! - `DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED`: `input` on the message-stream
//!   append route.
//! - `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`: the activity-worker write
//!   routes: the completion `result`, the failure's `failure.details` and the
//!   heartbeat `details`.
//! - `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED`: the workflow-worker write
//!   routes: every command payload member on workflow-task completion and
//!   the cancellation-scope checkpoint, the activity continuation's `result`
//!   and commands, and the query completion's `result_envelope`.
//!
//! The route guard authenticates the caller first. Every other route keeps its
//! existing parser. The generic normalizer below remains a test seam for
//! workflow-task completion identity (Server #1598).

use super::{
    Result, Runtime, RuntimeError, command_payloads,
    http::{AuthenticatedPrincipal, ObjectMembers},
    json_body::{self, Json},
    payload_limits, refuse,
};
use crate::codec::{AvroJsonError, ValueCodec};
use axum::{
    body::{Body, Bytes},
    extract::{FromRequest, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
};
#[cfg(test)]
use serde_json::Map;
use serde_json::{Value, json, value::RawValue};
use std::marker::PhantomData;

/// A control-plane route that admits Avro JSON in one payload member behind
/// its own startup switch. Each signal route has its own discovery member.
/// The two update routes share one switch and one member, and the
/// message-stream append route has its own. No member covers a route outside
/// its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ControlRoute {
    /// `POST /api/workflows/{workflow_id}/signal/{signal_name}`
    Current,
    /// `POST /api/workflows/{workflow_id}/runs/{run_id}/signal/{signal_name}`
    SelectedRun,
    /// `POST /api/workflows/{workflow_id}/signal-with-start/{signal_name}`,
    /// `signal_input` only.
    SignalWithStart,
    /// `POST /api/workflows/{workflow_id}/update/{update_name}`
    Update,
    /// `POST /api/workflows/{workflow_id}/runs/{run_id}/update/{update_name}`
    SelectedRunUpdate,
    /// `POST /api/workflows/{workflow_id}/message-streams/{stream_name}/messages`
    MessageStream,
}

impl ControlRoute {
    const ALL: [Self; 6] = [
        Self::Current, Self::SelectedRun, Self::SignalWithStart, Self::Update, Self::SelectedRunUpdate,
        Self::MessageStream,
    ];

    /// The `GET /api/cluster/info` `capabilities` member for this route.
    /// Version 1 of a member never covers any other route.
    pub(super) const fn capability(self) -> &'static str {
        match self {
            Self::Current => "avro_json_signal_input_v1",
            Self::SelectedRun => "avro_json_selected_run_signal_input_v1",
            Self::SignalWithStart => "avro_json_signal_with_start_input_v1",
            Self::Update | Self::SelectedRunUpdate => UPDATE_CAPABILITY,
            Self::MessageStream => MESSAGE_STREAM_CAPABILITY,
        }
    }

    /// The body member that carries the command arguments. On
    /// signal-with-start, `input` is the start input, which stays binary.
    const fn field(self) -> &'static str {
        match self {
            Self::Current | Self::SelectedRun | Self::Update | Self::SelectedRunUpdate | Self::MessageStream => "input",
            Self::SignalWithStart => "signal_input",
        }
    }

    /// The refusal of an Avro JSON request without a `request_id`. A stream
    /// append is keyed by its required `message_id`, which the ordinary
    /// append rules check, so it needs no `request_id`.
    const fn unkeyed(self) -> Option<&'static str> {
        match self {
            Self::Current | Self::SelectedRun | Self::SignalWithStart => Some("Avro JSON signals require a request ID."),
            Self::Update | Self::SelectedRunUpdate => Some("Avro JSON updates require a request ID."),
            Self::MessageStream => None,
        }
    }

    /// The startup setting that enables Avro JSON on this route.
    pub(super) const fn setting(self) -> &'static str {
        match self {
            Self::Current => "DW_AVRO_JSON_SIGNAL_INPUT_ENABLED",
            Self::SelectedRun => "DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED",
            Self::SignalWithStart => "DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED",
            Self::Update | Self::SelectedRunUpdate => "DW_AVRO_JSON_UPDATE_INPUT_ENABLED",
            Self::MessageStream => "DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED",
        }
    }

    fn enabled(self, runtime: &Runtime) -> bool {
        match self {
            Self::Current => runtime.avro_json_signal_input_enabled(),
            Self::SelectedRun => runtime.avro_json_selected_run_signal_input_enabled(),
            Self::SignalWithStart => runtime.avro_json_signal_with_start_input_enabled(),
            Self::Update | Self::SelectedRunUpdate => runtime.avro_json_update_input_enabled(),
            Self::MessageStream => runtime.avro_json_message_stream_input_enabled(),
        }
    }
}

/// The `GET /api/cluster/info` `capabilities` member for the message-stream
/// append route. Version 1 covers its `input` only and never widens.
pub(super) const MESSAGE_STREAM_CAPABILITY: &str = "avro_json_message_stream_input_v1";

/// The `GET /api/cluster/info` `capabilities` member for both update routes.
/// Version 1 covers `input` on exactly those two routes and never widens.
pub(super) const UPDATE_CAPABILITY: &str = "avro_json_update_input_v1";

/// Advertise only where a route can admit Avro JSON: its switch is on and
/// authentication is enforced. The `none` driver is refused before any
/// conversion, so it advertises nothing, as with activity-poll arguments.
pub(super) fn advertise(runtime: &Runtime, capabilities: &mut Value) {
    if runtime.auth.anonymous {
        return;
    }
    for route in ControlRoute::ALL {
        if route.enabled(runtime) {
            capabilities[route.capability()] = json!({"supported": true, "version": 1});
        }
    }
    if runtime.avro_json_activity_worker_input_enabled() {
        capabilities[ACTIVITY_WORKER_CAPABILITY] = json!({"supported": true, "version": 1});
    }
    if runtime.avro_json_workflow_worker_input_enabled() {
        capabilities[WORKFLOW_WORKER_CAPABILITY] = json!({"supported": true, "version": 1});
    }
}

/// The startup setting that enables Avro JSON for workflow-worker writes.
const WORKFLOW_WORKER_SETTING: &str = "DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED";

/// The startup setting that enables Avro JSON for activity-worker writes.
const ACTIVITY_WORKER_SETTING: &str = "DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED";

fn disabled_codec_message(setting: &str) -> String {
    format!(
        "unsupported_payload_codec: workflow payload codec \"avro-json\" is disabled on this route; set {setting}=true or use codec=\"avro\"."
    )
}

fn is_avro_json_value(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| fields.get("codec") == Some(&Value::String("avro-json".into())))
}

/// The `GET /api/cluster/info` `capabilities` member for the workflow-worker
/// write routes. Version 1 covers exactly the members of
/// [`WorkflowWorkerRoute`] and never widens.
pub(super) const WORKFLOW_WORKER_CAPABILITY: &str = "avro_json_workflow_worker_input_v1";

/// A workflow-worker write route that admits Avro JSON in its payload
/// members while `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkflowWorkerRoute {
    /// `POST /api/worker/workflow-tasks/{task_id}/complete`: each command's
    /// [`command_payloads::FIELDS`] members.
    TaskComplete,
    /// `POST /api/worker/workflow-tasks/{task_id}/cancellation-scopes/checkpoint`:
    /// the same command members, which the checkpoint applies as a
    /// completion does.
    ScopeCheckpoint,
    /// `POST /api/worker/activity-tasks/{task_id}/continuation/complete`, v1
    /// and v2: the activity `result` and `continuation.commands` members.
    ContinuationComplete,
    /// `POST /api/worker/query-tasks/{task_id}/complete`: `result_envelope`,
    /// the query result's Avro payload. Its `result` member is plain JSON
    /// returned to the caller as sent, so it is not a payload member.
    QueryComplete,
}

/// Binds a [`WorkflowWorkerBody`] to one route at compile time.
pub(super) trait AdmittedWorkflowRoute {
    const ROUTE: WorkflowWorkerRoute;
}

/// Workflow-task completion commands.
pub(super) struct WorkflowTaskComplete;
impl AdmittedWorkflowRoute for WorkflowTaskComplete {
    const ROUTE: WorkflowWorkerRoute = WorkflowWorkerRoute::TaskComplete;
}

/// Cancellation-scope checkpoint commands.
pub(super) struct ScopeCheckpoint;
impl AdmittedWorkflowRoute for ScopeCheckpoint {
    const ROUTE: WorkflowWorkerRoute = WorkflowWorkerRoute::ScopeCheckpoint;
}

/// The activity continuation's result and commands.
pub(super) struct ContinuationComplete;
impl AdmittedWorkflowRoute for ContinuationComplete {
    const ROUTE: WorkflowWorkerRoute = WorkflowWorkerRoute::ContinuationComplete;
}

/// The query completion's result envelope.
pub(super) struct QueryComplete;
impl AdmittedWorkflowRoute for QueryComplete {
    const ROUTE: WorkflowWorkerRoute = WorkflowWorkerRoute::QueryComplete;
}

/// One step from the body root towards an admitted payload member.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Member(&'static str),
    Index(usize),
    Field(String),
}

/// An Avro JSON envelope found in an admitted member, and the path to it.
struct Found<'a> {
    path: Vec<Step>,
    raw: &'a RawValue,
}

impl Found<'_> {
    /// The validation-error key, as the binary path names the member.
    fn field(&self) -> String {
        self.path
            .iter()
            .map(|step| match step {
                Step::Member(name) => (*name).to_owned(),
                Step::Index(index) => index.to_string(),
                Step::Field(name) => name.clone(),
            })
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// Reads borrowed JSON to PHP's depth, as the body itself is read.
fn borrowed<'a, T: serde::Deserialize<'a>>(raw: &'a [u8]) -> Option<T> {
    if payload_limits::depth(raw) > json_body::PHP_MAX_DEPTH {
        return None;
    }
    let mut deserializer = serde_json::Deserializer::from_slice(raw);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(value)
}

/// An object's members in order, each kept as raw text.
fn members(raw: &[u8]) -> Option<Vec<(String, &RawValue)>> {
    borrowed::<ObjectMembers<'_>>(raw).map(|ObjectMembers(members)| members)
}

fn is_avro_json_envelope(raw: &RawValue) -> bool {
    raw.get().starts_with('{')
        && members(raw.get().as_bytes())
            .is_some_and(|fields| fields.iter().any(|(name, value)| avro_json_codec(name, value)))
}

/// Every Avro JSON envelope in an admitted member of `route`, or `Err` when
/// a member on the path to one occurs more than once. Members that hold no
/// Avro JSON envelope are not inspected further, so a binary request is
/// never refused here.
fn workflow_envelopes(bytes: &[u8], route: WorkflowWorkerRoute) -> std::result::Result<Vec<Found<'_>>, ()> {
    let Some(root) = members(bytes) else { return Ok(Vec::new()) };
    let mut found = Vec::new();
    match route {
        WorkflowWorkerRoute::TaskComplete | WorkflowWorkerRoute::ScopeCheckpoint => {
            commands(&root, &[Step::Member("commands")], &mut found)?;
        }
        WorkflowWorkerRoute::ContinuationComplete => {
            root_member(&root, "result", &mut found)?;
            let continuations: Vec<&RawValue> = occurrences(&root, "continuation");
            let mut nested = Vec::new();
            for raw in &continuations {
                if let Some(fields) = raw.get().starts_with('{').then(|| members(raw.get().as_bytes())).flatten() {
                    commands(&fields, &[Step::Member("continuation"), Step::Member("commands")], &mut nested)?;
                }
            }
            if !nested.is_empty() && continuations.len() != 1 {
                return Err(());
            }
            found.extend(nested);
        }
        WorkflowWorkerRoute::QueryComplete => root_member(&root, "result_envelope", &mut found)?,
    }
    Ok(found)
}

fn occurrences<'a>(members: &[(String, &'a RawValue)], name: &str) -> Vec<&'a RawValue> {
    members.iter().filter(|(member, _)| member == name).map(|(_, raw)| *raw).collect()
}

/// One payload member of the body root.
fn root_member<'a>(
    root: &[(String, &'a RawValue)],
    name: &'static str,
    found: &mut Vec<Found<'a>>,
) -> std::result::Result<(), ()> {
    let values = occurrences(root, name);
    if let Some(raw) = values.iter().rev().find(|raw| is_avro_json_envelope(raw)) {
        if values.len() != 1 {
            return Err(());
        }
        found.push(Found { path: vec![Step::Member(name)], raw });
    }
    Ok(())
}

/// The payload members of each command under the one `commands` member of
/// `object`. A command's `type` selects its members, so a command holding an
/// envelope in one of them must name its `type` exactly once.
fn commands<'a>(
    object: &[(String, &'a RawValue)],
    prefix: &[Step],
    found: &mut Vec<Found<'a>>,
) -> std::result::Result<(), ()> {
    let lists = occurrences(object, "commands");
    let mut nested = Vec::new();
    for list in &lists {
        if !list.get().starts_with('[') {
            continue;
        }
        let Some(entries) = borrowed::<Vec<&RawValue>>(list.get().as_bytes()) else {
            continue;
        };
        for (index, command) in entries.into_iter().enumerate() {
            let Some(fields) = command.get().starts_with('{').then(|| members(command.get().as_bytes())).flatten() else {
                continue;
            };
            let types = occurrences(&fields, "type");
            let kind = match types.as_slice() {
                [kind] => serde_json::from_str::<String>(kind.get()).ok(),
                _ => None,
            };
            let admitted = kind.as_deref().and_then(|kind| {
                command_payloads::FIELDS.iter().find(|(name, _)| *name == kind).map(|(_, members)| *members)
            });
            for (name, raw) in &fields {
                let candidate = command_payloads::FIELDS.iter().any(|(_, members)| members.contains(&name.as_str()));
                if !candidate || !is_avro_json_envelope(raw) {
                    continue;
                }
                if types.len() > 1 {
                    return Err(());
                }
                if !admitted.is_some_and(|members| members.contains(&name.as_str())) {
                    // Not a payload member of this command type: the binary
                    // path answers for it, as it does today.
                    continue;
                }
                if occurrences(&fields, name).len() != 1 {
                    return Err(());
                }
                let mut path = prefix.to_vec();
                path.extend([Step::Index(index), Step::Field(name.clone())]);
                nested.push(Found { path, raw });
            }
        }
    }
    if !nested.is_empty() && lists.len() != 1 {
        return Err(());
    }
    found.extend(nested);
    Ok(())
}

/// A workflow-worker body and its exact request bytes. With the switch off
/// this is exactly the ordinary JSON extractor. With it on, every Avro JSON
/// envelope in an admitted payload member is converted to the canonical
/// binary envelope before the handler runs, so validation, request digests,
/// storage, history and export see only binary Avro.
pub(super) struct WorkflowWorkerBody<R>(pub(super) Value, pub(super) Bytes, pub(super) PhantomData<fn() -> R>);

impl<S: Send + Sync, R: AdmittedWorkflowRoute> FromRequest<S> for WorkflowWorkerBody<R> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> std::result::Result<Self, Response> {
        let route = R::ROUTE;
        let enabled = request.extensions().get::<Runtime>()
            .is_some_and(Runtime::avro_json_workflow_worker_input_enabled);
        if !enabled {
            let json_body::JsonWithBytes(body, bytes) = json_body::JsonWithBytes::<Value>::from_request(request, state)
                .await
                .map_err(IntoResponse::into_response)?;
            if let Ok(found) = workflow_envelopes(&bytes, route)
                && let Some(first) = found.first()
            {
                return Err(command_payloads::invalid(
                    &format!("{}.codec", first.field()),
                    &disabled_codec_message(WORKFLOW_WORKER_SETTING),
                )
                .into_response());
            }
            return Ok(Self(body, bytes, PhantomData));
        }

        let (parts, body) = request.into_parts();
        let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let selected = workflow_envelopes(&bytes, route);
        if !selected.as_ref().is_ok_and(Vec::is_empty)
            && parts.extensions.get::<AuthenticatedPrincipal>()
                .is_none_or(|principal| principal.principal.method == "none")
        {
            return Err(refuse(StatusCode::FORBIDDEN, "avro_json_requires_identity").into_response());
        }
        let runtime = parts.extensions.get::<Runtime>().cloned();
        let original = Request::from_parts(parts, Body::from(bytes.clone()));
        let Json(mut body) = Json::<Value>::from_request(original, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let selected = selected.map_err(|()| invalid_body().into_response())?;
        if !selected.is_empty() {
            let runtime = runtime.ok_or_else(|| unavailable().into_response())?;
            let inputs: Vec<(Vec<Step>, String, Box<RawValue>)> = selected
                .iter()
                .map(|found| (found.path.clone(), found.field(), found.raw.to_owned()))
                .collect();
            let converted = prepare_payloads(&runtime, inputs).await.map_err(IntoResponse::into_response)?;
            for (path, normalized) in converted {
                let mut target = &mut body;
                for step in &path {
                    target = match step {
                        Step::Member(name) => &mut target[*name],
                        Step::Field(name) => &mut target[name.as_str()],
                        Step::Index(index) => &mut target[*index],
                    };
                }
                *target = normalized;
            }
        }
        Ok(Self(body, bytes, PhantomData))
    }
}

/// Converts every envelope of one request under one codec permit, in
/// request order. The first refusal ends the request.
async fn prepare_payloads(
    runtime: &Runtime,
    inputs: Vec<(Vec<Step>, String, Box<RawValue>)>,
) -> Result<Vec<(Vec<Step>, Value)>> {
    let payload_limit = payload_limits::max_payload_bytes();
    let permit = runtime.signal_codec.clone().acquire_owned().await.map_err(|_| unavailable())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let codec = ValueCodec::new().map_err(|_| unavailable())?;
        inputs
            .into_iter()
            .map(|(path, field, input)| payload(&input, &field, &codec, payload_limit).map(|value| (path, value)))
            .collect()
    })
    .await
    .map_err(|_| unavailable())?
}

/// The `GET /api/cluster/info` `capabilities` member for the activity-worker
/// write routes. Version 1 covers exactly the three payload members of
/// [`ActivityWorkerRoute`] and never widens.
pub(super) const ACTIVITY_WORKER_CAPABILITY: &str = "avro_json_activity_worker_input_v1";

/// An activity-worker write route that admits Avro JSON in one payload member
/// while `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED` is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivityWorkerRoute {
    /// `POST /api/worker/activity-tasks/{task_id}/complete`, `result`.
    Complete,
    /// `POST /api/worker/activity-tasks/{task_id}/fail`, `failure.details`.
    Fail,
    /// `POST /api/worker/activity-tasks/{task_id}/heartbeat`, `details`.
    Heartbeat,
}

impl ActivityWorkerRoute {
    /// The members from the body root to the one payload this route admits.
    const fn path(self) -> &'static [&'static str] {
        match self {
            Self::Complete => &["result"],
            Self::Fail => &["failure", "details"],
            Self::Heartbeat => &["details"],
        }
    }

    fn field(self) -> String {
        self.path().join(".")
    }
}

/// Binds an [`ActivityWorkerBody`] to one route at compile time.
pub(super) trait AdmittedActivityRoute {
    const ROUTE: ActivityWorkerRoute;
}

/// The activity completion's `result`.
pub(super) struct ActivityComplete;
impl AdmittedActivityRoute for ActivityComplete {
    const ROUTE: ActivityWorkerRoute = ActivityWorkerRoute::Complete;
}

/// The activity failure's `failure.details`.
pub(super) struct ActivityFail;
impl AdmittedActivityRoute for ActivityFail {
    const ROUTE: ActivityWorkerRoute = ActivityWorkerRoute::Fail;
}

/// The activity heartbeat's `details`.
pub(super) struct ActivityHeartbeat;
impl AdmittedActivityRoute for ActivityHeartbeat {
    const ROUTE: ActivityWorkerRoute = ActivityWorkerRoute::Heartbeat;
}

/// An activity-worker body and its exact request bytes. With the switch off
/// this is exactly the ordinary `JsonWithBytes<Value>` extractor. With it on,
/// an Avro JSON envelope in the route's one payload member is converted to
/// the canonical binary envelope before the handler runs, so validation,
/// storage, history and export see only binary Avro. The bytes are the
/// original request, for checks that read repeated members.
pub(super) struct ActivityWorkerBody<R>(pub(super) Value, pub(super) Bytes, pub(super) PhantomData<fn() -> R>);

impl<S: Send + Sync, R: AdmittedActivityRoute> FromRequest<S> for ActivityWorkerBody<R> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> std::result::Result<Self, Response> {
        let route = R::ROUTE;
        let enabled = request.extensions().get::<Runtime>()
            .is_some_and(Runtime::avro_json_activity_worker_input_enabled);
        if !enabled {
            let json_body::JsonWithBytes(body, bytes) = json_body::JsonWithBytes::<Value>::from_request(request, state)
                .await
                .map_err(IntoResponse::into_response)?;
            let mut target = &body;
            for member in route.path() {
                target = &target[*member];
            }
            if is_avro_json_value(target) {
                let message = disabled_codec_message(ACTIVITY_WORKER_SETTING);
                let error = match route {
                    ActivityWorkerRoute::Complete | ActivityWorkerRoute::Heartbeat => RuntimeError::Protocol {
                        status: StatusCode::UNPROCESSABLE_ENTITY,
                        response: json!({
                            "reason": "unsupported_payload_codec",
                            "message": message,
                        }),
                    },
                    ActivityWorkerRoute::Fail => {
                        command_payloads::invalid(&format!("{}.codec", route.field()), &message)
                    }
                };
                return Err(error.into_response());
            }
            return Ok(Self(body, bytes, PhantomData));
        }

        let (parts, body) = request.into_parts();
        let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let selected = selected_payload(&bytes, route.path());
        if selected.is_some()
            && parts.extensions.get::<AuthenticatedPrincipal>()
                .is_none_or(|principal| principal.principal.method == "none")
        {
            return Err(refuse(StatusCode::FORBIDDEN, "avro_json_requires_identity").into_response());
        }
        let runtime = parts.extensions.get::<Runtime>().cloned();
        let original = Request::from_parts(parts, Body::from(bytes.clone()));
        let Json(mut body) = Json::<Value>::from_request(original, state)
            .await
            .map_err(IntoResponse::into_response)?;
        if let Some((input, unique)) = selected {
            if !unique {
                return Err(invalid_body().into_response());
            }
            let runtime = runtime.ok_or_else(|| unavailable().into_response())?;
            let field = route.field();
            let normalized = prepare_payload(&runtime, input.to_owned(), field)
                .await
                .map_err(IntoResponse::into_response)?;
            let mut target = &mut body;
            for member in route.path() {
                target = &mut target[*member];
            }
            *target = normalized;
        }
        Ok(Self(body, bytes, PhantomData))
    }
}

/// The Avro JSON envelope at `path`, and whether every member along that
/// path occurs exactly once. A repeated member is refused rather than
/// resolved, so the converted value is the one every JSON reader would see.
fn selected_payload<'a>(bytes: &'a [u8], path: &[&str]) -> Option<(&'a RawValue, bool)> {
    let ObjectMembers(members) = serde_json::from_slice(bytes).ok()?;
    let (name, rest) = path.split_first()?;
    let candidates: Vec<&RawValue> =
        members.into_iter().filter(|(member, _)| member == name).map(|(_, raw)| raw).collect();
    let mut selected = None;
    for raw in &candidates {
        let found = if rest.is_empty() {
            serde_json::from_str::<ObjectMembers<'_>>(raw.get())
                .is_ok_and(|ObjectMembers(fields)| fields.iter().any(|(name, value)| avro_json_codec(name, value)))
                .then_some((*raw, true))
        } else {
            selected_payload(raw.get().as_bytes(), rest)
        };
        if found.is_some() {
            selected = found;
        }
    }
    selected.map(|(raw, unique)| (raw, unique && candidates.len() == 1))
}

async fn prepare_payload(runtime: &Runtime, input: Box<RawValue>, field: String) -> Result<Value> {
    let payload_limit = payload_limits::max_payload_bytes();
    let permit = runtime.signal_codec.clone().acquire_owned().await.map_err(|_| unavailable())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let codec = ValueCodec::new().map_err(|_| unavailable())?;
        payload(&input, &field, &codec, payload_limit)
    })
    .await
    .map_err(|_| unavailable())?
}

/// Binds a [`ControlBody`] extractor to one route at compile time, so a
/// handler can only consult its own route's switch.
pub(super) trait AdmittedRoute {
    const ROUTE: ControlRoute;
}

/// The keyed current-run signal route.
pub(super) struct CurrentRun;
impl AdmittedRoute for CurrentRun {
    const ROUTE: ControlRoute = ControlRoute::Current;
}

/// The selected-run signal route.
pub(super) struct SelectedRun;
impl AdmittedRoute for SelectedRun {
    const ROUTE: ControlRoute = ControlRoute::SelectedRun;
}

/// The signal-with-start route's `signal_input`.
pub(super) struct SignalWithStart;
impl AdmittedRoute for SignalWithStart {
    const ROUTE: ControlRoute = ControlRoute::SignalWithStart;
}

/// The current-run update route.
pub(super) struct Update;
impl AdmittedRoute for Update {
    const ROUTE: ControlRoute = ControlRoute::Update;
}

/// The selected-run update route.
pub(super) struct SelectedRunUpdate;
impl AdmittedRoute for SelectedRunUpdate {
    const ROUTE: ControlRoute = ControlRoute::SelectedRunUpdate;
}

/// The message-stream append route.
pub(super) struct MessageStreamAppend;
impl AdmittedRoute for MessageStreamAppend {
    const ROUTE: ControlRoute = ControlRoute::MessageStream;
}

/// A signal, update or stream append body. With the route's startup switch
/// off this is exactly the JSON body.
pub(super) struct ControlBody<R = CurrentRun>(pub(super) Value, PhantomData<fn() -> R>);

async fn ordinary_body<S: Send + Sync>(request: Request, state: &S) -> std::result::Result<Value, Response> {
    Json::<Value>::from_request(request, state).await.map(|Json(body)| body).map_err(IntoResponse::into_response)
}

impl<S: Send + Sync, R: AdmittedRoute> FromRequest<S> for ControlBody<R> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> std::result::Result<Self, Response> {
        let route = R::ROUTE;
        // The guard installs the namespace runtime. No request can supply it.
        if !request.extensions().get::<Runtime>().is_some_and(|runtime| route.enabled(runtime)) {
            let body = ordinary_body(request, state).await?;
            if is_avro_json_value(&body[route.field()]) {
                return Err(command_payloads::invalid(
                    &format!("{}.codec", route.field()),
                    &disabled_codec_message(route.setting()),
                )
                .into_response());
            }
            return Ok(Self(body, PhantomData));
        }

        let (parts, body) = request.into_parts();
        let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let selected = keyed_signal_input(&bytes, route.field());
        let runtime = parts.extensions.get::<Runtime>().cloned();
        if selected.is_some()
            && parts.extensions.get::<AuthenticatedPrincipal>()
                .is_none_or(|principal| principal.principal.method == "none")
        {
            return Err(refuse(StatusCode::FORBIDDEN, "avro_json_requires_identity").into_response());
        }
        let original = Request::from_parts(parts, Body::from(bytes.clone()));
        let mut body = ordinary_body(original, state).await?;
        if let Some((input, occurrences)) = selected {
            if occurrences != 1 {
                return Err(invalid_body().into_response());
            }
            if let Some(message) = route.unkeyed()
                && body["request_id"].as_str().is_none_or(|key| key.trim().is_empty())
            {
                return Err(command_payloads::invalid("request_id", message).into_response());
            }
            let runtime = runtime.ok_or_else(|| unavailable().into_response())?;
            let normalized = prepare_signal_input(&runtime, input.to_owned(), route.field())
                .await
                .map_err(IntoResponse::into_response)?;
            body[route.field()] = normalized;
        }
        Ok(Self(body, PhantomData))
    }
}

fn keyed_signal_input<'a>(bytes: &'a [u8], field: &str) -> Option<(&'a RawValue, usize)> {
    let ObjectMembers(members) = serde_json::from_slice(bytes).ok()?;
    let inputs = members.into_iter().filter(|(name, _)| name == field);
    let mut count = 0;
    let mut selected = None;
    for (_, raw) in inputs {
        count += 1;
        if serde_json::from_str::<ObjectMembers<'_>>(raw.get()).is_ok_and(|ObjectMembers(fields)| {
            fields.iter().any(|(name, value)| avro_json_codec(name, value))
        }) {
            selected = Some(raw);
        }
    }
    selected.map(|raw| (raw, count))
}

async fn prepare_signal_input(runtime: &Runtime, input: Box<RawValue>, field: &'static str) -> Result<Value> {
    let payload_limit = payload_limits::max_payload_bytes();
    let permit = runtime.signal_codec.clone().acquire_owned().await.map_err(|_| unavailable())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let codec = ValueCodec::new().map_err(|_| unavailable())?;
        payload(&input, field, &codec, payload_limit)
    })
    .await
    .map_err(|_| unavailable())?
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum Route {
    ControlInput,
    WorkflowCompletion,
}

#[cfg(test)]
async fn prepare(runtime: &Runtime, route: Route, bytes: Vec<u8>) -> Result<Value> {
    let payload_limit = payload_limits::max_payload_bytes();
    let (gate, request_limit) = match route {
        Route::ControlInput => (runtime.signal_codec.clone(), payload_limit),
        Route::WorkflowCompletion => (
            runtime.transition_codec.clone(),
            payload_limits::max_completion_bytes(),
        ),
    };
    if bytes.len() > request_limit {
        return Err(oversized());
    }
    let permit = gate.acquire_owned().await.map_err(|_| unavailable())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        normalize(route, &bytes, request_limit, payload_limit)
    })
    .await
    .map_err(|_| unavailable())?
}

#[cfg(test)]
fn oversized() -> RuntimeError {
    refuse(StatusCode::PAYLOAD_TOO_LARGE, "avro_json_request_too_large")
}

fn unavailable() -> RuntimeError {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "avro_json_codec_unavailable",
    )
}

fn invalid_body() -> RuntimeError {
    refuse(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_avro_json_request",
    )
}

#[cfg(test)]
fn normalize(
    route: Route,
    bytes: &[u8],
    request_limit: usize,
    payload_limit: usize,
) -> Result<Value> {
    if bytes.len() > request_limit {
        return Err(oversized());
    }
    if payload_limits::depth(bytes) > json_body::PHP_MAX_DEPTH {
        return Err(invalid_body());
    }
    let codec = ValueCodec::new().map_err(|_| unavailable())?;
    let ObjectMembers(body) =
        serde_json::from_slice::<ObjectMembers<'_>>(bytes).map_err(|_| invalid_body())?;
    render_object(body, |name, raw| match (route, name) {
        (Route::ControlInput, "input") => payload(raw, "input", &codec, payload_limit),
        (Route::WorkflowCompletion, "commands") if raw.get().starts_with('[') => {
            let commands =
                serde_json::from_str::<Vec<&RawValue>>(raw.get()).map_err(|_| invalid_body())?;
            commands
                .into_iter()
                .enumerate()
                .map(|(index, raw)| completion_command(index, raw, &codec, payload_limit))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array)
        }
        _ => ordinary(raw),
    })
}

#[cfg(test)]
fn completion_command(
    index: usize,
    raw: &RawValue,
    codec: &ValueCodec,
    payload_limit: usize,
) -> Result<Value> {
    if !raw.get().starts_with('{') {
        return ordinary(raw);
    }
    let ObjectMembers(command) =
        serde_json::from_str::<ObjectMembers<'_>>(raw.get()).map_err(|_| invalid_body())?;
    let kind = command
        .iter()
        .find(|(name, _)| name == "type")
        .and_then(|(_, raw)| serde_json::from_str::<String>(raw.get()).ok());
    let fields = command_payloads::FIELDS
        .iter()
        .find(|(name, _)| Some(*name) == kind.as_deref())
        .map_or(&[][..], |(_, fields)| *fields);
    render_object(command, |name, raw| {
        if fields.contains(&name) {
            payload(
                raw,
                &format!("commands.{index}.{name}"),
                codec,
                payload_limit,
            )
        } else {
            ordinary(raw)
        }
    })
}

#[cfg(test)]
fn render_object(
    members: Vec<(String, &RawValue)>,
    mut render: impl FnMut(&str, &RawValue) -> Result<Value>,
) -> Result<Value> {
    let mut object = Map::new();
    for (name, raw) in members {
        if object.contains_key(&name) {
            return Err(invalid_body());
        }
        let value = render(&name, raw)?;
        object.insert(name, value);
    }
    Ok(Value::Object(object))
}

fn ordinary(raw: &RawValue) -> Result<Value> {
    json_body::from_slice(raw.get().as_bytes()).map_err(|_| invalid_body())
}

fn avro_json_codec(name: &str, raw: &RawValue) -> bool {
    name == "codec"
        && serde_json::from_str::<String>(raw.get()).is_ok_and(|codec| codec == "avro-json")
}

fn payload(raw: &RawValue, path: &str, codec: &ValueCodec, payload_limit: usize) -> Result<Value> {
    if !raw.get().starts_with('{') {
        return ordinary(raw);
    }
    let ObjectMembers(fields) =
        serde_json::from_str::<ObjectMembers<'_>>(raw.get()).map_err(|_| invalid_body())?;
    if !fields.iter().any(|(name, raw)| avro_json_codec(name, raw)) {
        return ordinary(raw);
    }
    let datum = match fields.as_slice() {
        [(tag, kind), (name, value)] if name == "value" && avro_json_codec(tag, kind) => *value,
        [(name, value), (tag, kind)] if name == "value" && avro_json_codec(tag, kind) => *value,
        _ => {
            return Err(command_payloads::invalid(
                path,
                "Avro JSON requires exactly the codec and value fields.",
            ));
        }
    };
    let blob = codec
        .transcode_avro_json(datum.get().as_bytes(), payload_limit)
        .map_err(|error| match error {
            AvroJsonError::InputSize | AvroJsonError::OutputSize => {
                refuse(StatusCode::PAYLOAD_TOO_LARGE, "avro_json_payload_too_large")
            }
            AvroJsonError::Encode => unavailable(),
            _ => command_payloads::invalid(path, &error.to_string()),
        })?;
    Ok(json!({"codec":"avro","blob":blob}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::to_bytes, http::header};
    use crate::codec::OrderedValue;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
    use std::path::Path;
    use tower::ServiceExt;

    // Published PHP 2.11.8 wrote these frames for the same map in two wire orders.
    const SORTED: &str = "wwHioz3/VYAiNw4EAmEEAgJiBAQA";
    const REVERSED: &str = "wwHioz3/VYAiNw4EAmIEBAJhBAIA";
    const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
    const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":2}}}"#;
    const DB_NAME: &str = "ingress.sqlite";

    fn map(a: &str, b: &str) -> String {
        format!(r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{a},{b}}}}}}}}}"#)
    }

    fn json_envelope(datum: &str) -> String {
        format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
    }

    fn binary_envelope(blob: &str) -> String {
        json!({"codec":"avro","blob":blob}).to_string()
    }

    fn input(name: &str, id: &str, envelope: &str) -> Vec<u8> {
        format!(r#"{{"{name}":"{id}","input":{envelope}}}"#).into_bytes()
    }

    fn completion(task: &Value, commands: &str) -> Vec<u8> {
        let attempt = &task["workflow_task_attempt"];
        let owner = &task["lease_owner"];
        format!(
            r#"{{"lease_owner":{owner},"workflow_task_attempt":{attempt},"commands":[{commands}]}}"#
        )
        .into_bytes()
    }

    async fn runtime(dir: &Path) -> Runtime {
        let runtime = Runtime::open(dir.join(DB_NAME).to_str().unwrap(), "test-token".into())
            .await
            .unwrap();
        let map_parameter = json!([{"name":"value","type":"array","required":true,
            "variadic":false,"default_available":false,"allows_null":false}]);
        runtime.register(json!({
            "worker_id":"ingress-worker","task_queue":"ingress","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[],
            "capabilities":["workflow_updates","message_streams"],
            "capability_manifest":{
                "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"}
            },
            "workflow_command_contracts":{"echo":{
                "signals":["notify"],"signal_contracts":[{"name":"notify","parameters":map_parameter}],
                "updates":["revise"],"update_validators":[],
                "update_contracts":[{"name":"revise","parameters":map_parameter}]
            }}
        })).await.unwrap();
        runtime
    }

    async fn db(dir: &Path) -> SqliteConnection {
        SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(dir.join(DB_NAME))
                .read_only(true),
        )
        .await
        .unwrap()
    }

    async fn start(runtime: &Runtime, workflow_id: &str) {
        runtime
            .start(
                json!({"workflow_id":workflow_id,"workflow_type":"echo",
            "task_queue":"ingress","input":[]}),
                None,
            )
            .await
            .unwrap();
    }

    async fn poll(runtime: &Runtime) -> Value {
        let answer = runtime
            .poll(
                json!({"worker_id":"ingress-worker","task_queue":"ingress","timeout_seconds":0}),
                "workflow",
                "1.20",
            )
            .await
            .unwrap();
        assert!(answer["task"].is_object(), "{answer}");
        answer["task"].clone()
    }

    async fn signal_http(
        app: &Router,
        route: &str,
        token: Option<&str>,
        namespace: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(route)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-durable-workflow-control-plane-version", "2");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(namespace) = namespace {
            request = request.header("x-namespace", namespace);
        }
        let response = app.clone()
            .oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    async fn signal_counts(dir: &Path) -> (i64, i64, i64, i64) {
        let mut connection = db(dir).await;
        sqlx::query_as("SELECT
            (SELECT COUNT(*) FROM workflow_commands),
            (SELECT COUNT(*) FROM workflow_signal_records),
            (SELECT COUNT(*) FROM workflow_history_events),
            (SELECT COUNT(*) FROM workflow_tasks)")
            .fetch_one(&mut connection).await.unwrap()
    }

    #[tokio::test]
    async fn keyed_signal_http_preserves_authority_and_typed_receipts() {
        const ROUTE: &str = "/api/workflows/http-ingress/signal/notify";
        const TENANT_TOKEN: &str = "fixture-keyed-tenant-operator-only";
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await.with_role_tokens(
            Some("fixture-worker".into()), Some("fixture-operator".into()), None,
        ).with_auth_options(false, true);
        let (status, _) = runtime.upsert_runtime_credential("fixture-other-namespace", json!({
            "token":TENANT_TOKEN,"subject":"fixture:operator","roles":["operator"],
            "tenant":"other","claims":{}
        })).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        start(&runtime, "http-ingress").await;
        let _ = poll(&runtime).await;
        let disabled = super::super::router(runtime.clone());
        let enabled = super::super::router(runtime.clone().with_avro_json_signal_input(true));
        let anonymous = super::super::router(
            runtime.clone().with_auth_options(true, false).with_avro_json_signal_input(true),
        );
        let array = |value: &str| {
            format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{value}]}}}}}}"#)
        };
        let forward = json_envelope(&array(&map(A, B)));
        let reverse = json_envelope(&array(&map(B, A)));
        let request = |envelope: &str| input("request_id", "http-key", envelope);
        let before = signal_counts(dir.path()).await;

        // A held codec permit would prevent conversion. These admissions must
        // refuse while the permit is still held.
        let permit = runtime.signal_codec.clone().acquire_owned().await.unwrap();
        // The selected-run route shares the extractor under its own switch.
        const SELECTED: &str = "/api/workflows/http-ingress/runs/any-run/signal/notify";
        let selected_enabled =
            super::super::router(runtime.clone().with_avro_json_selected_run_signal_input(true));
        let selected_anonymous = super::super::router(
            runtime.clone().with_auth_options(true, false).with_avro_json_selected_run_signal_input(true),
        );
        for (route, enabled, anonymous) in
            [(ROUTE, &enabled, &anonymous), (SELECTED, &selected_enabled, &selected_anonymous)]
        {
            let untrusted = [
                (enabled, None, None, StatusCode::UNAUTHORIZED, "unauthorized"),
                (enabled, Some("fixture-worker"), None, StatusCode::FORBIDDEN, "forbidden"),
                (enabled, Some(TENANT_TOKEN), None, StatusCode::FORBIDDEN, "forbidden"),
                (enabled, Some("fixture-operator"), Some("missing-namespace"),
                    StatusCode::NOT_FOUND, "namespace_not_found"),
                (anonymous, None, None, StatusCode::FORBIDDEN, "avro_json_requires_identity"),
            ];
            for (router, token, namespace, expected, reason) in untrusted {
                let answer = tokio::time::timeout(std::time::Duration::from_secs(2),
                    signal_http(router, route, token, namespace, request(&forward)))
                    .await.expect("refusal must precede codec work");
                assert_eq!(answer.0, expected, "{route}: {}", answer.1);
                assert_eq!(answer.1["reason"], reason, "{route}");
            }
        }
        drop(permit);

        let token = Some("fixture-operator");
        let inactive = signal_http(&disabled, ROUTE, token, None, request(&forward)).await;
        assert_eq!(inactive.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", inactive.1);
        assert!(!inactive.1.to_string().contains("durable_workflow.protocol.ArrayValue"));
        assert_eq!(signal_counts(dir.path()).await, before);

        let codec = ValueCodec::new().unwrap();
        let reverse_blob = codec.encode_ordered_value(&OrderedValue::Array(vec![OrderedValue::Map(vec![
            ("b".into(), OrderedValue::Long(2)), ("a".into(), OrderedValue::Long(1)),
        ])])).unwrap();
        let canonical = codec.transcode_avro_json(array(&map(A, B)).as_bytes(), 2048).unwrap();
        assert_ne!(canonical, reverse_blob);
        let accepted = signal_http(&disabled, ROUTE, token, None,
            request(&binary_envelope(&reverse_blob))).await;
        assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
        assert_eq!(accepted.1["retained"], false);
        let once = signal_counts(dir.path()).await;
        assert_eq!(once.1, before.1 + 1);
        assert_eq!(once.2, before.2 + 1);
        for envelope in [&forward, &reverse, &binary_envelope(&canonical)] {
            let retry = signal_http(&enabled, ROUTE, token, None, request(envelope)).await;
            assert_eq!(retry.0, StatusCode::ACCEPTED, "{}", retry.1);
            for field in ["command_id", "run_id", "command_sequence"] {
                assert_eq!(retry.1[field], accepted.1[field]);
            }
            assert_eq!(retry.1["retained"], true);
        }
        let changed = B.replace("\"long\":2", "\"long\":3");
        let envelope = json_envelope(&array(&map(A, &changed)));
        let conflict = signal_http(&enabled, ROUTE, token, None, request(&envelope)).await;
        assert_eq!(conflict.0, StatusCode::CONFLICT, "{}", conflict.1);
        assert_eq!(conflict.1["reason"], "request_id_conflict");
        assert_eq!(signal_counts(dir.path()).await, once);

        let mut connection = db(dir.path()).await;
        let signals: Vec<(String, String)> = sqlx::query_as(
            "SELECT payload_codec,arguments FROM workflow_signal_records"
        ).fetch_all(&mut connection).await.unwrap();
        assert_eq!(signals, [("avro".into(), reverse_blob.clone())]);

        let selected = format!("/api/workflows/http-ingress/runs/{}/signal/notify",
            accepted.1["run_id"].as_str().unwrap());
        let raw = input("request_id", "fresh-http-key", &reverse);
        let refused = signal_http(&enabled, &selected, token, None, raw.clone()).await;
        assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
        assert_eq!(signal_counts(dir.path()).await, once);
        let fresh = signal_http(&enabled, ROUTE, token, None, raw).await;
        assert_eq!(fresh.0, StatusCode::ACCEPTED, "{}", fresh.1);
        assert_eq!(fresh.1["retained"], false);
        let stored: (String, String) = sqlx::query_as(
            "SELECT payload_codec,arguments FROM workflow_signal_records WHERE workflow_command_id=?"
        ).bind(fresh.1["command_id"].as_str().unwrap()).fetch_one(&mut connection).await.unwrap();
        // The conversion keeps the caller's member order (Server #1794): the
        // reversed Avro JSON is stored as the reversed binary writer's bytes.
        assert_eq!(stored, ("avro".into(), reverse_blob));
        drop(connection);
        runtime.close().await;
    }

    #[tokio::test]
    async fn keyed_signal_http_rejects_ambiguous_and_over_budget_input_without_writes() {
        const ROUTE: &str = "/api/workflows/http-bounds/signal/notify";
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "http-bounds").await;
        let app = super::super::router(runtime.clone().with_avro_json_signal_input(true));
        let before = signal_counts(dir.path()).await;
        let token = Some("test-token");
        let too_deep = format!("{}{{\"value\":null}}{}",
            r#"{"value":{"durable_workflow.protocol.ArrayValue":{"items":["#.repeat(66),
            "]}}}".repeat(66));
        let too_many = format!(
            r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{}]}}}}}}"#,
            vec![r#"{"value":null}"#; 16_384].join(",")
        );
        let byte_limit = payload_limits::max_payload_bytes();
        let expanded = format!(
            r#"{{"value":{{"durable_workflow.protocol.StringValue":{{"string":"{}"}}}}}}"#,
            "x".repeat(byte_limit / 4 * 3 + 64)
        );
        let oversized = "x".repeat(byte_limit);
        for (raw, status) in [
            (br#"{"request_id":"bad","input":{"codec":"avro-json","value":{"value":null}},"inp\u0075t":[]}"#.to_vec(), StatusCode::UNPROCESSABLE_ENTITY),
            (br#"{"request_id":"bad","input":{"codec":"avro-json","co\u0064ec":"avro-json","value":{"value":null}}}"#.to_vec(), StatusCode::UNPROCESSABLE_ENTITY),
            (br#"{"request_id":"bad","input":{"codec":"avro-json","value":{"value":null,"val\u0075e":null}}}"#.to_vec(), StatusCode::UNPROCESSABLE_ENTITY),
            (br#"{"input":{"codec":"avro-json","value":{"value":null}}}"#.to_vec(), StatusCode::UNPROCESSABLE_ENTITY),
            (input("request_id", "bad", &json_envelope(&too_deep)), StatusCode::UNPROCESSABLE_ENTITY),
            (input("request_id", "bad", &json_envelope(&too_many)), StatusCode::UNPROCESSABLE_ENTITY),
            (input("request_id", "bad", &json_envelope(&expanded)), StatusCode::PAYLOAD_TOO_LARGE),
            (input("request_id", "bad", &json_envelope(&oversized)), StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let result = signal_http(&app, ROUTE, token, None, raw).await;
            assert_eq!(result.0, status, "{}", result.1);
            assert_eq!(signal_counts(dir.path()).await, before);
        }
        runtime.close().await;
    }

    #[tokio::test]
    async fn keyed_signal_parser_preserves_memo_and_unselected_input() {
        use crate::runtime::runtime_credentials::Principal;

        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        let body = br#"{
            "request_id":"untouched", "memo":{"empty":{},"list":{"1":"second","0":"first"}},
            "signal_input":{"z":"first","a":"second"},
            "input":{"value":{"value":null},"codec":"avro-json"}
        }"#;
        let mut expected: Value = json_body::from_slice(body).unwrap();
        let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.as_slice())).unwrap();
        request.extensions_mut().insert(AuthenticatedPrincipal {
            principal: Principal::role("operator", "token", false),
        });
        request.extensions_mut().insert(runtime.clone().with_avro_json_signal_input(true));
        let ControlBody::<CurrentRun>(parsed, _) =
            ControlBody::from_request(request, &()).await.unwrap();
        let codec = ValueCodec::new().unwrap();
        let binary = codec.transcode_avro_json(br#"{"value":null}"#, 2048).unwrap();
        expected["input"] = json!({"codec":"avro","blob":binary});
        assert_eq!(expected["signal_input"], json!({"z":"first","a":"second"}));
        assert_eq!(parsed, expected);
        runtime.close().await;
    }

    async fn assert_disabled_response(response: Response, setting: &str) {
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["message"].as_str().is_some_and(|text| {
                text.starts_with("unsupported_payload_codec") && text.contains(setting)
            }),
            "expected {setting} in refusal message, got {body}"
        );
    }

    #[tokio::test]
    async fn signal_with_start_parser_converts_only_signal_input() {
        use crate::runtime::runtime_credentials::Principal;

        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        let body = br#"{
            "request_id":"untouched", "memo":{"list":{"1":"second","0":"first"}},
            "input":{"value":{"value":null},"codec":"avro-json"},
            "signal_input":{"codec":"avro-json","value":{"value":null}}
        }"#;
        let mut expected: Value = json_body::from_slice(body).unwrap();
        let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.as_slice())).unwrap();
        request.extensions_mut().insert(AuthenticatedPrincipal {
            principal: Principal::role("operator", "token", false),
        });
        // The keyed signal switch alone does not enable this route; an avro-json signal_input is refused naming its setting.
        let mut keyed_only = Request::builder().header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.as_slice())).unwrap();
        keyed_only.extensions_mut().insert(runtime.clone().with_avro_json_signal_input(true));
        let refused = ControlBody::<SignalWithStart>::from_request(keyed_only, &()).await.err().unwrap();
        assert_disabled_response(refused, "DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED").await;

        request.extensions_mut().insert(runtime.clone().with_avro_json_signal_with_start_input(true));
        let ControlBody::<SignalWithStart>(parsed, _) =
            ControlBody::from_request(request, &()).await.unwrap();
        let codec = ValueCodec::new().unwrap();
        let binary = codec.transcode_avro_json(br#"{"value":null}"#, 2048).unwrap();
        // The start input is left for the ordinary start parser to refuse.
        expected["signal_input"] = json!({"codec":"avro","blob":binary});
        assert_eq!(expected["input"]["codec"], "avro-json");
        assert_eq!(parsed, expected);
        runtime.close().await;
    }

    #[tokio::test]
    async fn message_stream_parser_keeps_plain_json_and_converts_only_input() {
        use crate::runtime::runtime_credentials::Principal;

        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        let request = |body: &[u8], runtime: Runtime| {
            let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_vec())).unwrap();
            request.extensions_mut().insert(AuthenticatedPrincipal {
                principal: Principal::role("operator", "token", false),
            });
            request.extensions_mut().insert(runtime);
            request
        };
        // An object keeps its members, with the switch off and on.
        let plain = br#"{"message_id":"m1","input":{"z":"first","a":"second"},"memo":{"1":"x","0":"y"}}"#;
        let expected: Value = serde_json::from_slice(plain).unwrap();
        for runtime in [runtime.clone(), runtime.clone().with_avro_json_message_stream_input(true)] {
            let ControlBody::<MessageStreamAppend>(parsed, _) =
                ControlBody::from_request(request(plain, runtime), &()).await.unwrap();
            assert_eq!(parsed, expected);
        }
        let body = br#"{"message_id":"m1","signal_input":{"codec":"avro-json","value":{"value":null}},
            "input":{"codec":"avro-json","value":{"value":null}}}"#;
        // The update switch does not enable this route; an avro-json input is refused naming its setting.
        let refused = ControlBody::<MessageStreamAppend>::from_request(
            request(body, runtime.clone().with_avro_json_update_input(true)), &()).await.err().unwrap();
        assert_disabled_response(refused, "DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED").await;
        let ControlBody::<MessageStreamAppend>(parsed, _) = ControlBody::from_request(
            request(body, runtime.clone().with_avro_json_message_stream_input(true)), &()).await.unwrap();
        let binary = ValueCodec::new().unwrap().transcode_avro_json(br#"{"value":null}"#, 2048).unwrap();
        assert_eq!(parsed["input"], json!({"codec":"avro","blob":binary}));
        assert_eq!(parsed["signal_input"]["codec"], "avro-json");
        runtime.close().await;
    }

    #[tokio::test]
    async fn activity_worker_parser_converts_only_its_route_member() {
        use crate::runtime::runtime_credentials::Principal;

        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        let envelope = r#"{"value":{"value":null},"codec":"avro-json"}"#;
        let body = format!(
            r#"{{"result":{envelope},"details":{envelope},"failure":{{"details":{envelope},"message":"m"}},"memo":{{"1":"b","0":"a"}}}}"#
        );
        let expected: Value = json_body::from_slice(body.as_bytes()).unwrap();
        let binary = json!({"codec":"avro","blob":ValueCodec::new().unwrap()
            .transcode_avro_json(br#"{"value":null}"#, 2048).unwrap()});
        async fn parse<R: AdmittedActivityRoute>(runtime: Runtime, body: &str) -> (Value, Bytes) {
            let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned())).unwrap();
            request.extensions_mut().insert(AuthenticatedPrincipal {
                principal: Principal::role("worker", "token", false),
            });
            request.extensions_mut().insert(runtime);
            let ActivityWorkerBody::<R>(parsed, raw, _) =
                ActivityWorkerBody::from_request(request, &()).await.unwrap();
            (parsed, raw)
        }
        // Switch off: an avro-json envelope in the route's member is refused naming its setting.
        let mut off_req = Request::builder().header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.clone())).unwrap();
        off_req.extensions_mut().insert(AuthenticatedPrincipal {
            principal: Principal::role("worker", "token", false),
        });
        off_req.extensions_mut().insert(runtime.clone());
        let refused = ActivityWorkerBody::<ActivityComplete>::from_request(off_req, &()).await.err().unwrap();
        assert_disabled_response(refused, "DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED").await;
        let on = runtime.clone().with_avro_json_activity_worker_input(true);
        for (pointer, parsed) in [
            ("/result", parse::<ActivityComplete>(on.clone(), &body).await),
            ("/failure/details", parse::<ActivityFail>(on.clone(), &body).await),
            ("/details", parse::<ActivityHeartbeat>(on.clone(), &body).await),
        ] {
            let mut want = expected.clone();
            *want.pointer_mut(pointer).unwrap() = binary.clone();
            assert_eq!(parsed.0, want, "{pointer}");
            assert_eq!(parsed.1, body.as_bytes(), "{pointer}: the original bytes");
        }
        runtime.close().await;
    }

    #[tokio::test]
    async fn workflow_worker_parser_converts_exactly_its_route_members() {
        use crate::runtime::runtime_credentials::Principal;

        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        let envelope = r#"{"value":{"value":null},"codec":"avro-json"}"#;
        let binary = json!({"codec":"avro","blob":ValueCodec::new().unwrap()
            .transcode_avro_json(br#"{"value":null}"#, 2048).unwrap()});
        // Every FIELDS member of its own command type, built from the list so
        // a payload member added later is covered here too. Then a
        // payload-named member of a type that has no such member (with and
        // without other payload members), an unknown type and a plain
        // failure detail, which stay as sent.
        let mut entries = Vec::new();
        let mut admitted = Vec::new();
        for (index, (kind, members)) in command_payloads::FIELDS.iter().enumerate() {
            let fields: Vec<String> = members.iter().map(|member| format!(r#""{member}":{envelope}"#)).collect();
            entries.push(format!(r#"{{"type":"{kind}",{}}}"#, fields.join(",")));
            admitted.extend(members.iter().map(|member| format!("/commands/{index}/{member}")));
        }
        assert_eq!(admitted.len(), 11, "ten command types, eleven members");
        for extra in [
            format!(r#"{{"type":"start_timer","result":{envelope}}}"#),
            format!(r#"{{"type":"complete_workflow","arguments":{envelope}}}"#),
            format!(r#"{{"type":"schedule_activity","result":{envelope}}}"#),
            format!(r#"{{"type":"not_a_command","arguments":{envelope}}}"#),
            format!(r#"{{"type":"fail_workflow","message":"m","details":{envelope}}}"#),
            format!(r#"{{"result":{envelope}}}"#),
        ] {
            entries.push(extra);
        }
        let commands = format!("[{}]", entries.join(","));
        let completion = format!(r#"{{"lease_owner":"w","workflow_task_attempt":1,"result":{envelope},"commands":{commands}}}"#);
        let continuation = format!(
            r#"{{"activity_attempt_id":"a","result":{envelope},"result_envelope":{envelope},"commands":[{{"type":"complete_workflow","result":{envelope}}}],
                "continuation":{{"version":2,"commands":{commands}}},"workflow_poll":{{}}}}"#
        );
        let query = format!(r#"{{"lease_owner":"w","result":{envelope},"result_envelope":{envelope}}}"#);
        async fn parse<R: AdmittedWorkflowRoute>(runtime: Runtime, body: &str) -> std::result::Result<Value, Response> {
            let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned())).unwrap();
            request.extensions_mut().insert(AuthenticatedPrincipal {
                principal: Principal::role("worker", "token", false),
            });
            request.extensions_mut().insert(runtime);
            WorkflowWorkerBody::<R>::from_request(request, &()).await.map(|WorkflowWorkerBody(parsed, raw, _)| {
                assert_eq!(raw, body.as_bytes(), "the original bytes");
                parsed
            })
        }
        let expect = |body: &str, pointers: &[String]| {
            let mut want: Value = json_body::from_slice(body.as_bytes()).unwrap();
            for pointer in pointers {
                *want.pointer_mut(pointer).unwrap() = binary.clone();
            }
            want
        };
        // Switch off: avro-json envelopes in admitted workflow-worker members are refused naming the setting.
        for refused in [
            parse::<WorkflowTaskComplete>(runtime.clone(), &completion).await.unwrap_err(),
            parse::<ScopeCheckpoint>(runtime.clone(), &completion).await.unwrap_err(),
            parse::<ContinuationComplete>(runtime.clone(), &continuation).await.unwrap_err(),
            parse::<QueryComplete>(runtime.clone(), &query).await.unwrap_err(),
        ] {
            assert_disabled_response(refused, "DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED").await;
        }
        // Switch off: a non-avro-json body passes through untouched.
        let plain_completion = r#"{"lease_owner":"w","workflow_task_attempt":1,"commands":[]}"#;
        assert_eq!(
            parse::<WorkflowTaskComplete>(runtime.clone(), plain_completion).await.unwrap(),
            expect(plain_completion, &[]),
        );
        let on = runtime.clone().with_avro_json_workflow_worker_input(true);
        let in_commands = |prefix: &str| admitted.iter().map(|pointer| format!("{prefix}{pointer}")).collect::<Vec<_>>();
        for (parsed, body, pointers) in [
            (parse::<WorkflowTaskComplete>(on.clone(), &completion).await, &completion, in_commands("")),
            (parse::<ScopeCheckpoint>(on.clone(), &completion).await, &completion, in_commands("")),
            (parse::<ContinuationComplete>(on.clone(), &continuation).await, &continuation,
                [vec!["/result".to_owned()], in_commands("/continuation")].concat()),
            (parse::<QueryComplete>(on.clone(), &query).await, &query, vec!["/result_envelope".to_owned()]),
        ] {
            assert_eq!(parsed.unwrap(), expect(body, &pointers), "{body}");
        }
        // A member on the path to an envelope that occurs twice is refused.
        for (route, body) in [
            ("task", format!(r#"{{"commands":[{{"type":"complete_workflow","result":{envelope},"result":null}}]}}"#)),
            ("task", format!(r#"{{"commands":[{{"type":"complete_workflow","type":"complete_workflow","result":{envelope}}}]}}"#)),
            ("task", format!(r#"{{"commands":[{{"type":"complete_workflow","result":{envelope}}}],"commands":[]}}"#)),
            ("continuation", format!(r#"{{"result":{envelope},"result":null}}"#)),
            ("continuation", format!(r#"{{"continuation":{{"commands":[{{"type":"complete_workflow","result":{envelope}}}]}},"continuation":{{}}}}"#)),
            ("continuation", format!(r#"{{"continuation":{{"commands":[{{"type":"complete_workflow","result":{envelope}}}],"commands":[]}}}}"#)),
            ("query", format!(r#"{{"result_envelope":null,"result_envelope":{envelope}}}"#)),
        ] {
            let refused = match route {
                "task" => parse::<WorkflowTaskComplete>(on.clone(), &body).await,
                "continuation" => parse::<ContinuationComplete>(on.clone(), &body).await,
                _ => parse::<QueryComplete>(on.clone(), &body).await,
            }
            .unwrap_err();
            assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            let answer = to_bytes(refused.into_body(), 4096).await.unwrap();
            assert!(String::from_utf8_lossy(&answer).contains("invalid_avro_json_request"), "{body}");
        }
        // Repeated members that hold no Avro JSON keep the ordinary parser's
        // answer, so a binary request is never refused here.
        let binary_twice = r#"{"commands":[{"type":"complete_workflow","type":"complete_workflow","result":null,"result":null}],"commands":[]}"#;
        assert_eq!(parse::<WorkflowTaskComplete>(on.clone(), binary_twice).await.unwrap(), expect(binary_twice, &[]));
        // A deep but valid datum (50 Values, 200 JSON levels: past
        // serde_json's default nesting) is admitted as the body itself is read.
        let deep = format!("{}{{\"value\":null}}{}",
            r#"{"value":{"durable_workflow.protocol.ArrayValue":{"items":["#.repeat(49), "]}}}".repeat(49));
        let body = format!(r#"{{"result_envelope":{{"codec":"avro-json","value":{deep}}}}}"#);
        let parsed = parse::<QueryComplete>(on.clone(), &body).await.unwrap();
        assert_eq!(parsed["result_envelope"]["codec"], "avro", "{}", parsed["result_envelope"]);
        // The none driver is refused before any conversion.
        let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(query.clone())).unwrap();
        request.extensions_mut().insert(AuthenticatedPrincipal { principal: Principal::role("worker", "none", false) });
        request.extensions_mut().insert(on.clone());
        let refused = WorkflowWorkerBody::<QueryComplete>::from_request(request, &()).await.err().unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        runtime.close().await;
    }

    #[test]
    fn retains_raw_numbers_and_rejects_ambiguous_envelopes_before_projection() {
        let convert = |raw: &[u8]| normalize(Route::ControlInput, raw, 4096, 2048);
        let datum =
            r#"{"value":{"durable_workflow.protocol.LongValue":{"long":9007199254740993}}}"#;
        let forward = input("message_id", "exact", &json_envelope(datum));
        let reverse = input(
            "message_id",
            "exact",
            &format!(r#"{{"value":{datum},"codec":"avro-json"}}"#),
        );
        let normalized = convert(&forward).unwrap();
        assert_eq!(convert(&reverse).unwrap(), normalized);
        let blob = normalized["input"]["blob"].as_str().unwrap();
        assert_eq!(
            ValueCodec::new().unwrap().decode(blob).unwrap(),
            crate::codec::Value::Long(9007199254740993)
        );
        for raw in [
            br#"{"input":{"codec":"avro-json","value":{"value":null},"value":{"value":null}}}"#.as_slice(),
            br#"{"input":{"codec":"avro-json","co\u0064ec":"avro","value":{"value":null}}}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":null,"val\u0075e":null}}}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":null},"external_payload":{}}}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":null}},"inp\u0075t":[]}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":{"durable_workflow.protocol.LongValue":{"long":1e0}}}}}"#,
        ] {
            assert!(convert(raw).is_err());
        }
        for legacy in [
            br#"{"codec":"avro","blob":"cGFkZA=="}"#.as_slice(),
            br#"{"codec":"avro","external_payload":{"id":"external-example"}}"#,
        ] {
            let expected: Value = serde_json::from_slice(legacy).unwrap();
            let raw = format!(r#"{{"input":{}}}"#, std::str::from_utf8(legacy).unwrap());
            assert_eq!(convert(raw.as_bytes()).unwrap()["input"], expected);
        }
    }

    #[test]
    fn keeps_protected_frames_opaque_and_limits_conversion_to_selected_fields() {
        use apache_avro::{GenericSingleObjectWriter, Schema, types::Value as Datum};
        let schema = Schema::parse_str(include_str!(
            "../../schema/durable_workflow.protocol.ProtectedValue.v1.avsc"
        ))
        .unwrap();
        let datum = Datum::Record(vec![
            ("dw_protected".into(), Datum::Int(1)),
            ("alg".into(), Datum::String("xchacha20poly1305-ietf".into())),
            ("key_id".into(), Datum::String("fixture.v1".into())),
            ("nonce".into(), Datum::Bytes(vec![0; 24])),
            ("ciphertext".into(), Datum::Bytes(vec![0; 16])),
        ]);
        let mut frame = Vec::new();
        GenericSingleObjectWriter::new_with_capacity(&schema, 0)
            .unwrap()
            .write_value_ref(&datum, &mut frame)
            .unwrap();
        let blob = STANDARD.encode(frame);
        crate::codec::protected_frame(&blob).unwrap().unwrap();
        let envelope = binary_envelope(&blob);
        let tagged = json_envelope(r#"{"value":null}"#);
        let raw = format!(r#"{{"input":{envelope},"context":{{"ordinary":{tagged}}}}}"#);
        let normalized = normalize(Route::ControlInput, raw.as_bytes(), raw.len(), 2048).unwrap();
        assert_eq!(normalized["input"], json!({"codec":"avro","blob":blob}));
        assert_eq!(normalized["context"]["ordinary"]["codec"], "avro-json");
        assert!(matches!(
            normalize(Route::ControlInput, raw.as_bytes(), raw.len() - 1, 2048),
            Err(RuntimeError::Refused {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn stream_receipts_keep_the_first_wire_identity_and_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "stream-identity").await;
        let (json_a, json_b) = (json_envelope(&map(A, B)), json_envelope(&map(B, A)));
        let (sorted, reversed) = (binary_envelope(SORTED), binary_envelope(REVERSED));
        let alternate_base64 = binary_envelope(&format!("{}\n{}", &SORTED[..8], &SORTED[8..]));

        // The identity is the stored bytes, and Avro JSON is stored in its
        // member order (Server #1794): each encoding matches the other in
        // the same map order and conflicts in the other order.
        for (id, envelope, status, position) in [
            ("one", &json_a, StatusCode::ACCEPTED, 1),
            ("one", &json_b, StatusCode::CONFLICT, 1),
            ("one", &sorted, StatusCode::OK, 1),
            ("one", &reversed, StatusCode::CONFLICT, 1),
            ("one", &alternate_base64, StatusCode::CONFLICT, 1),
            ("two", &reversed, StatusCode::ACCEPTED, 2),
            ("two", &json_b, StatusCode::OK, 2),
            ("two", &json_a, StatusCode::CONFLICT, 2),
            ("two", &sorted, StatusCode::CONFLICT, 2),
        ] {
            let body = prepare(
                &runtime,
                Route::ControlInput,
                input("message_id", id, envelope),
            )
            .await
            .unwrap();
            let actual = runtime
                .append_message("stream-identity", "inbox", body, json!({}))
                .await
                .unwrap();
            assert_eq!(actual.0, status, "{}", actual.1);
            assert_eq!(actual.1["position"], position);
            if status == StatusCode::CONFLICT {
                assert_eq!(actual.1["reason"], "message_identity_conflict");
            }
        }
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT position,payload_codec,payload_blob FROM workflow_inbound_stream_items ORDER BY position",
        ).fetch_all(&mut db(dir.path()).await).await.unwrap();
        assert_eq!(
            rows,
            [
                (1, "avro".into(), SORTED.into()),
                (2, "avro".into(), REVERSED.into())
            ]
        );
        let deliveries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_signal_records")
            .fetch_one(&mut db(dir.path()).await)
            .await
            .unwrap();
        assert_eq!(deliveries, 2);
        runtime.close().await;
    }

    #[tokio::test]
    async fn completion_normalizes_all_commands_before_receipt_history_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "completion-identity").await;
        let task = poll(&runtime).await;
        let task_id = task["task_id"].as_str().unwrap();
        let run_id = task["run_id"].as_str().unwrap();
        let (json_a, json_b) = (json_envelope(&map(A, B)), json_envelope(&map(B, A)));
        let (sorted, reversed) = (binary_envelope(SORTED), binary_envelope(REVERSED));
        let commands = |side_effect: &str, result: &str| {
            format!(
                r#"{{"type":"record_side_effect","result":{side_effect}}},{{"type":"complete_workflow","result":{result}}}"#
            )
        };
        let mut conn = db(dir.path()).await;
        let event_count = "SELECT COUNT(*) FROM workflow_history_events";
        let before: i64 = sqlx::query_scalar(event_count)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let invalid = completion(
            &task,
            &commands(
                &json_a,
                r#"{"codec":"avro-json","value":{"value":null,"value":null}}"#,
            ),
        );
        assert!(
            prepare(&runtime, Route::WorkflowCompletion, invalid)
                .await
                .is_err()
        );
        let after: i64 = sqlx::query_scalar(event_count)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(after, before);
        let claim: (String, Option<String>) = sqlx::query_as(
            "SELECT status,(SELECT receipt FROM dw_task_completions c WHERE c.task_id=t.id) FROM workflow_tasks t WHERE id=$1",
        ).bind(task_id).fetch_one(&mut conn).await.unwrap();
        assert_eq!(claim, ("leased".into(), None));

        for (envelope, recorded) in [(&json_a, true), (&sorted, false)] {
            let body = prepare(
                &runtime,
                Route::WorkflowCompletion,
                completion(&task, &commands(envelope, envelope)),
            )
            .await
            .unwrap();
            let answer = runtime
                .complete_workflow(task_id, body, None, Some("1.20"))
                .await
                .unwrap();
            assert_eq!(answer["recorded"], recorded, "{answer}");
            if !recorded {
                assert_eq!(answer["reason"], "already_completed");
            }
        }
        // Avro JSON keeps its member order (Server #1794), so the reversed
        // members are the reversed binary's bytes: a different request.
        for (side_effect, result) in [(&json_b, &json_b), (&sorted, &reversed)] {
            let different = prepare(
                &runtime,
                Route::WorkflowCompletion,
                completion(&task, &commands(side_effect, result)),
            )
            .await
            .unwrap();
            assert!(matches!(
                runtime.complete_workflow(task_id, different, None, Some("1.20")).await,
                Err(RuntimeError::Protocol {status: StatusCode::CONFLICT, response}) if response["recorded"] == false
            ));
        }
        let outputs: Vec<(String,)> =
            sqlx::query_as("SELECT output FROM workflow_runs WHERE id=$1")
                .bind(run_id)
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(outputs, [(SORTED.into(),)]);
        let bundle = runtime
            .history_export("completion-identity", run_id, None, None)
            .await
            .unwrap()
            .to_string();
        assert!(bundle.contains(SORTED), "{bundle}");
        assert!(!bundle.contains(REVERSED) && !bundle.contains("avro-json"));
        runtime.close().await;
    }

    #[tokio::test]
    async fn keyed_signals_and_updates_reuse_the_retained_typed_intent() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "typed-identity").await;
        let _ = poll(&runtime).await;
        let args = |map: &str| {
            format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{map}]}}}}}}"#)
        };
        let (json_a, json_b) = (
            json_envelope(&args(&map(A, B))),
            json_envelope(&args(&map(B, A))),
        );
        let codec = ValueCodec::new().unwrap();
        let sorted = codec
            .transcode_avro_json(args(&map(A, B)).as_bytes(), 2048)
            .unwrap();
        let reversed = codec
            .encode_ordered_value(&OrderedValue::Array(vec![OrderedValue::Map(vec![
                ("b".into(), OrderedValue::Long(2)),
                ("a".into(), OrderedValue::Long(1)),
            ])]))
            .unwrap();
        assert_ne!(sorted, reversed);
        let sorted_wire = binary_envelope(&sorted);
        let reversed_wire = binary_envelope(&reversed);

        let mut ids = None;
        for envelope in [&reversed_wire, &json_a, &json_b, &sorted_wire] {
            let signal = prepare(
                &runtime,
                Route::ControlInput,
                input("request_id", "same-signal", envelope),
            )
            .await
            .unwrap();
            let update = prepare(
                &runtime,
                Route::ControlInput,
                input("request_id", "same-update", envelope),
            )
            .await
            .unwrap();
            let signal = runtime
                .signal("typed-identity", None, "notify", signal, None)
                .await
                .unwrap();
            let (_, update) = runtime
                .update_workflow("typed-identity", None, "revise", update, None, None)
                .await
                .unwrap();
            let pair = (
                signal["command_id"].as_str().unwrap().to_owned(),
                update["update_id"].as_str().unwrap().to_owned(),
            );
            if let Some(expected) = &ids {
                assert_eq!(&pair, expected);
                assert_eq!(update["retained"], true);
            } else {
                assert_eq!(update["update_status"], "accepted", "{update}");
                ids = Some(pair);
            }
        }
        let different = json_envelope(&args(&map(
            r#""a":{"value":{"durable_workflow.protocol.DoubleValue":{"double":1.0}}}"#,
            B,
        )));
        let signal = prepare(
            &runtime,
            Route::ControlInput,
            input("request_id", "same-signal", &different),
        )
        .await
        .unwrap();
        let update = prepare(
            &runtime,
            Route::ControlInput,
            input("request_id", "same-update", &different),
        )
        .await
        .unwrap();
        assert!(
            matches!(runtime.signal("typed-identity", None, "notify", signal, None).await,
            Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict")
        );
        assert!(
            matches!(runtime.update_workflow("typed-identity", None, "revise", update, None, None).await,
            Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict")
        );
        let mut conn = db(dir.path()).await;
        for query in [
            "SELECT payload_codec,arguments FROM workflow_signal_records",
            "SELECT payload_codec,arguments FROM workflow_updates",
        ] {
            let rows: Vec<(String, String)> =
                sqlx::query_as(query).fetch_all(&mut conn).await.unwrap();
            assert_eq!(rows, [("avro".into(), reversed.clone())]);
        }

        for (id, first, changed) in [
            (
                "signed-zero",
                r#""a":{"value":{"durable_workflow.protocol.DoubleValue":{"double":0.0}}}"#,
                r#""a":{"value":{"durable_workflow.protocol.DoubleValue":{"double":-0.0}}}"#,
            ),
            (
                "unicode-spelling",
                r#""a":{"value":{"durable_workflow.protocol.StringValue":{"string":"\u00e9"}}}"#,
                r#""a":{"value":{"durable_workflow.protocol.StringValue":{"string":"e\u0301"}}}"#,
            ),
        ] {
            let first = json_envelope(&args(&map(first, B)));
            let changed = json_envelope(&args(&map(changed, B)));
            let prepare_case = |envelope| {
                prepare(
                    &runtime,
                    Route::ControlInput,
                    input("request_id", id, envelope),
                )
            };
            let first = prepare_case(&first).await.unwrap();
            let changed = prepare_case(&changed).await.unwrap();
            runtime
                .signal("typed-identity", None, "notify", first.clone(), None)
                .await
                .unwrap();
            let (_, update) = runtime
                .update_workflow("typed-identity", None, "revise", first, None, None)
                .await
                .unwrap();
            assert_eq!(update["update_status"], "accepted", "{update}");
            assert!(matches!(
                runtime.signal("typed-identity", None, "notify", changed.clone(), None).await,
                Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict"
            ));
            assert!(matches!(
                runtime.update_workflow("typed-identity", None, "revise", changed, None, None).await,
                Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict"
            ));
        }

        runtime.close().await;
    }
}
