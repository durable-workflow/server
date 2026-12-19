//! Server #1746 (slice 5): cancellation and continuation of a service call
//! linked to a workflow run, as the published engine and Server run them:
//! - an operator's cancel of a call whose `cancellation_policy` propagates to
//!   its linked workflow cancels that workflow first
//!   (`DefaultServiceControlPlane::cancelCall`);
//! - an open `workflow_run` call follows its target's continue-as-new to the
//!   successor run (`LinkedServiceCallCloser::advanceForContinuation`);
//! - a cooperative cancellation request for a caller waiting on a sync call
//!   is refused unless the call can carry it
//!   (`ServiceOperationCancellation::unsupportedReason` and the Server's
//!   `NexusCooperativeCancellationPolicy::requestUnavailable`);
//! - the caller's delivery at the call asks the target run the call started
//!   to cancel under the caller's root request and budget, and waits with
//!   its claim released until the call closes
//!   (`ServiceOperationCancellation::prepare` and `validateBoundary`);
//! - a selection handle whose lone operation is a call (`callKindAt`) is
//!   prepared the same way (slice 8).
//!
//! Differences from the engine:
//! - A wait held by a selection handle records the handle, and the same
//!   handle resumes it. The engine's wait accepts only a delivery at the
//!   call, so its handle can never take the delivery.
//! - An open sync call with no linked target run refuses the request with
//!   `nexus_cancellation_owner_unavailable`. The engine accepts one still
//!   `accepted`, because its scheduler (protocol 1.21) cancels an undispatched
//!   call when its caller is cancelled; Native runs every handler at
//!   admission and has no such scheduler, so the delivery could never prepare.
//! - A delivery at a call that already closed is delivered at once, without
//!   asking its target to cancel. The engine would ask an open target and
//!   then wait for a close that the closed call never delivers.
//! - A refused preparation answers 409 with the delivery body, naming the
//!   `nexus_cancellation_*` reason. The engine raises it as a `LogicException`.
//! - The target's active-claim check compares the claim's worker with a fresh
//!   registration, not its registration incarnation hash.
use super::*;
use crate::runtime::child_cancellation::ChildBoundary;
use crate::runtime::cooperative::CLAIM_KEY;
use crate::runtime::transaction::Transaction;
use crate::runtime::worker_poll_fence::WorkerPollFence;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// The capability a worker advertises to take a Nexus cancellation.
pub(crate) const NEXUS_CAPABILITY: &str = "nexus_cooperative_cancellation";
/// The server capability naming the binding kinds a Nexus cancellation
/// reaches, and those kinds (`NexusCooperativeCancellationPolicy`).
pub(crate) const BINDING_KINDS_CAPABILITY: &str = "nexus_cooperative_cancellation_binding_kinds";
pub(crate) const BINDING_KINDS: &[&str] = &["workflow_run"];
/// A run's service-call and cooperative cancellation events, for the replay
/// gate (`requiresCapabilityForReplay`).
pub(super) const REPLAY_EVENTS_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','CooperativeCancellationRequested','CooperativeCancellationDelivered') ORDER BY sequence";
const COOPERATIVE_CAPABILITY: &str = "cooperative_cancellation";
const MINIMUM_PROTOCOL_VERSION: &str = "1.20";
/// The task payload key that holds a delivery waiting on a call.
pub(crate) const SERVICE_WAIT: &str = "cancellation_service_wait";
pub(crate) const NOT_SUPPORTED: &str = "nexus_cooperative_cancellation_not_supported";
const OWNER_UNAVAILABLE: &str = "nexus_cancellation_owner_unavailable";

/// A caller run's service-call admission and terminal events.
pub(super) const CALLER_EVENTS_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ServiceOperationScheduled','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled') ORDER BY sequence";
/// A call by id, bound to its caller run (`callAt`).
pub(super) const CALLER_CALL_SQL: &str = "SELECT c.*,d.call_deadline_at FROM workflow_service_calls c LEFT JOIN dw_service_call_deadlines d ON d.service_call_id=c.id WHERE c.id=$1 AND c.caller_namespace=$2 AND c.caller_workflow_instance_id=$3 AND c.caller_workflow_run_id=$4";
/// A call's linked run, in its target namespace and instance.
pub(super) const TARGET_RUN_SQL: &str = "SELECT * FROM workflow_runs WHERE id=$1 AND namespace=$2 AND workflow_instance_id=$3";
/// A call's linked instance, in its target namespace.
pub(super) const TARGET_INSTANCE_SQL: &str = "SELECT current_run_id FROM workflow_instances WHERE id=$1 AND namespace=$2";
/// A run's live workflow-task claims.
pub(super) const LIVE_CLAIMS_SQL: &str = "SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='leased' AND lease_expires_at>$2 ORDER BY id";
/// The workers registered on a queue.
pub(super) const QUEUE_WORKERS_SQL: &str = "SELECT worker_id,runtime,sdk_version,build_id,status,last_heartbeat_at,supported_workflow_types,workflow_definition_fingerprints,capabilities FROM workflow_worker_registrations WHERE namespace=$1 AND task_queue=$2 ORDER BY worker_id";
/// A run's start, for the definition fingerprint it was pinned to.
pub(super) const STARTED_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1";
/// The latest released workflow tasks of a run, which hold a waiting delivery.
pub(super) const HELD_TASKS_SQL: &str = "SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' ORDER BY created_at DESC,id DESC LIMIT 20";
/// The open `workflow_run` calls linked to a run that continues as new.
pub(super) const CONTINUED_CALLS_SQL: &str = "SELECT c.*,d.call_deadline_at FROM workflow_service_calls c LEFT JOIN dw_service_call_deadlines d ON d.service_call_id=c.id WHERE c.linked_workflow_run_id=$1 AND c.resolved_binding_kind='workflow_run' AND c.status IN ('pending','accepted','started') ORDER BY c.created_at,c.id";

/// The context a propagated cancel records on the target
/// (`CommandContext::controlPlane`).
fn control_plane_context() -> Value {
    json!({"caller": {"type": "control_plane", "label": "Control Plane"}, "auth": {"status": "not_applicable", "method": "none"}})
}

fn open_status(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

/// `waitsForCompletion` on an admission event.
fn waits_for_completion(event_type: &str, payload: &Value) -> bool {
    if event_type == "ServiceOperationScheduled" {
        payload["workflow_resume_on_admission"] == false
    } else {
        payload["wait_for"] == "completed"
    }
}

/// A caller's admission events, each with whether a terminal event at its
/// sequence resolved it.
struct Admissions {
    events: Vec<(String, Value)>,
    resolved: Vec<i64>,
}

impl Admissions {
    /// The admissions of sync calls that wait for completion and have not
    /// resolved, in history order. `started_only` reads only
    /// `ServiceCallStarted`, as the Server's `pendingCalls` does.
    fn open_sync(&self, started_only: bool) -> Vec<&(String, Value)> {
        self.events.iter()
            .filter(|(kind, payload)| (!started_only || kind == "ServiceCallStarted")
                && payload["operation_mode"] == "sync" && waits_for_completion(kind, payload)
                && payload["sequence"].as_i64().is_some_and(|sequence| !self.resolved.contains(&sequence)))
            .collect()
    }

    /// The first admission of a call (`validateOwnership`).
    fn first_for(&self, call_id: &str) -> Option<&(String, Value)> {
        self.events.iter().find(|(_, payload)| payload["service_call_id"] == call_id)
    }

    /// The first admission at a sequence (`callAt`).
    fn at(&self, sequence: i64) -> Option<&(String, Value)> {
        self.events.iter().find(|(_, payload)| payload["sequence"].as_i64() == Some(sequence))
    }
}

/// `ServiceCallCancellationOrigin::validateOwnership` and
/// `validateTargetCreation`: the call started the target as a new run, under a
/// policy that allows cancel and propagates it, and the caller waits for it.
fn ownership_failure(call: &Call, caller: (&str, &str, &str), target: (&str, &str, &str), admissions: &Admissions) -> Option<&'static str> {
    let policy = array_value(&call.cancellation_policy);
    if call.binding_kind.as_deref() != Some("workflow_run") || at(&policy, "allow_cancel") != &Value::Bool(true)
        || at(&policy, "propagate_to_linked_workflow") != &Value::Bool(true)
    {
        return Some("nexus_cancellation_binding_or_policy_not_supported");
    }
    let (caller_namespace, caller_instance, caller_run) = caller;
    let (target_namespace, target_instance, target_run) = target;
    if call.caller_namespace.as_deref() != Some(caller_namespace) || call.caller_instance.as_deref() != Some(caller_instance)
        || call.caller_run.as_deref() != Some(caller_run) || call.target_namespace.as_deref() != Some(target_namespace)
        || call.linked_instance.as_deref() != Some(target_instance) || call.linked_run.as_deref() != Some(target_run)
    {
        return Some("nexus_cancellation_owner_target_mismatch");
    }
    let admitted = admissions.first_for(&call.id).is_some_and(|(kind, payload)| {
        payload["sequence"].as_i64().is_some_and(|sequence| sequence >= 1) && payload["operation_mode"] == "sync"
            && waits_for_completion(kind, payload)
    });
    if !admitted {
        return Some("nexus_cancellation_original_admission_missing");
    }
    let start = at(&call.metadata, "control_plane");
    if !is_array(start) || at(start, "started") != &Value::Bool(true) || at(start, "outcome") != "started_new"
        || at(start, "workflow_instance_id").as_str() != call.linked_instance.as_deref()
        || at(start, "workflow_run_id").as_str() != call.linked_run.as_deref()
    {
        return Some("nexus_cancellation_target_not_created_by_call");
    }
    None
}

/// The Server's `NexusCooperativeCancellationPolicy::supports`: cooperative
/// cancellation at protocol 1.20, and the Nexus capability.
pub(crate) fn supports(capabilities: &Value, protocol: &str) -> bool {
    crate::runtime::cooperative::supports(capabilities, protocol)
        && capabilities.as_array().is_some_and(|items| items.iter().any(|item| item == NEXUS_CAPABILITY))
}

/// `NexusCooperativeCancellationPolicy::requiresCapabilityForReplay` over a
/// run's service-call and cooperative cancellation events, each `(history
/// sequence, type, payload)` in history order. A run that holds a
/// cancellation request needs the capability to replay it when it delivered
/// a request at a service call, or has a sync call that waits for completion
/// and either has not resolved or resolved after the request with no delivery
/// recorded yet.
pub(crate) fn requires_capability_for_replay(events: &[(i64, String, Value)], request_command: &str, delivery_sequence: Option<i64>) -> bool {
    if !events.iter().any(|(_, kind, _)| kind == "ServiceCallStarted") {
        return false;
    }
    let mut calls = Vec::new();
    let mut outcomes = std::collections::BTreeMap::new();
    let mut request_sequence = None;
    for (sequence, kind, payload) in events {
        match kind.as_str() {
            "CooperativeCancellationDelivered" if payload["call_kind"] == "service_operation" => return true,
            "CooperativeCancellationRequested" if payload["workflow_command_id"] == request_command => request_sequence = Some(*sequence),
            "ServiceCallStarted" if payload["operation_mode"] == "sync" && payload["wait_for"] == "completed" => {
                calls.push(payload["sequence"].as_i64());
            }
            "ServiceCallCompleted" | "ServiceCallFailed" | "ServiceCallCancelled" => {
                outcomes.insert(payload["sequence"].as_i64(), *sequence);
            }
            _ => {}
        }
    }
    calls.iter().any(|call| match outcomes.get(call) {
        None => true,
        Some(outcome) => delivery_sequence.is_none() && request_sequence.is_none_or(|request| *outcome > request),
    })
}

/// The selection handle a held service wait was held for (slice 8), as the
/// wait's `boundary` records it.
pub(crate) fn held_boundary(sequence: i64, call_kind: &str, operation_sequence: Option<i64>, operation_span: i64) -> Value {
    json!({"sequence": sequence, "call_kind": call_kind, "operation_sequence": operation_sequence,
        "operation_sequence_span": operation_span})
}

/// The call sequence a delivery may resume a held service wait at, or `None`
/// when the delivery names another boundary. A wait held by a delivery at
/// the call resumes only there (`ServiceOperationCancellation::
/// validateBoundary`). A wait held by a selection handle over the call
/// records that handle as its `boundary` and resumes only at the same
/// handle (slice 8). The engine's wait records no handle, so its next
/// delivery at the handle answers `cancellation_wait_boundary_mismatch`.
fn held_member(wait: &Value, sequence: i64, call_kind: &str, operation_sequence: Option<i64>, operation_span: i64) -> Option<i64> {
    match wait.get("boundary").filter(|boundary| !boundary.is_null()) {
        Some(boundary) => (boundary == &held_boundary(sequence, call_kind, operation_sequence, operation_span))
            .then(|| wait["sequence"].as_i64()).flatten(),
        None => (call_kind == "service_operation" && wait["sequence"].as_i64() == Some(sequence)).then_some(sequence),
    }
}

fn string_list(value: Option<Value>) -> Vec<String> {
    value.and_then(|value| value.as_array().cloned()).unwrap_or_default().iter()
        .filter_map(|item| item.as_str().map(str::to_owned)).collect()
}

/// A registered worker on a queue, as the policy reads it.
struct Worker {
    worker_id: String,
    fresh: bool,
    build_id: Option<String>,
    types: Vec<String>,
    capabilities: Vec<String>,
    fingerprints: Value,
    view: Value,
}

store_methods! {
    /// `WorkflowReplayEligibility::allows`' Nexus clause for a run that holds
    /// a cancellation request: whether its history needs a worker with the
    /// Nexus capability. One indexed read of the run's service-call and
    /// cooperative cancellation events; a run without a request reads nothing.
    pub(crate) async fn nexus_capability_required_for_replay(connection: &mut DB::Connection, run: &DB::Row) -> Result<bool> {
        let Some(request) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(false);
        };
        let rows = Self::query(REPLAY_EVENTS_SQL).bind(DB::string(run, "id")?.as_str()).fetch_all(&mut *connection).await?;
        let events = rows.iter()
            .map(|row| Ok((DB::number(row, "sequence")?, DB::string(row, "event_type")?, DB::document_row(row, "payload")?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(requires_capability_for_replay(&events, &request, DB::optional_number(run, "cancellation_delivery_sequence")?))
    }

    async fn caller_admissions(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Admissions> {
        let mut admissions = Admissions { events: Vec::new(), resolved: Vec::new() };
        for row in Self::query(CALLER_EVENTS_SQL).bind(run_id).fetch_all(&mut **tx).await? {
            let kind = DB::string(&row, "event_type")?;
            let payload = DB::document_row(&row, "payload")?;
            if matches!(kind.as_str(), "ServiceOperationScheduled" | "ServiceCallStarted") {
                admissions.events.push((kind, payload));
            } else if let Some(sequence) = payload["sequence"].as_i64() {
                admissions.resolved.push(sequence);
            }
        }
        Ok(admissions)
    }

    /// `callAt`: the call an admission names, bound to the caller run. One
    /// the caller's history names but storage lacks is
    /// `nexus_cancellation_original_admission_missing`.
    async fn caller_call(tx: &mut Transaction<'_, DB>, run: &DB::Row, admission: &Value) -> Result<std::result::Result<Call, &'static str>> {
        let namespace = DB::optional_string(run, "namespace")?.unwrap_or_else(|| "default".into());
        let row = Self::query(CALLER_CALL_SQL).bind(admission["service_call_id"].as_str().unwrap_or_default())
            .bind(namespace.as_str()).bind(DB::string(run, "workflow_instance_id")?.as_str()).bind(DB::string(run, "id")?.as_str())
            .fetch_optional(&mut **tx).await?;
        Ok(match row {
            Some(row) => Ok(Self::service_call_row(&row)?),
            None => Err("nexus_cancellation_original_admission_missing"),
        })
    }

    /// The run a call is linked to, in its target namespace and instance.
    async fn linked_target(tx: &mut Transaction<'_, DB>, call: &Call) -> Result<Option<DB::Row>> {
        let (Some(run), Some(instance)) = (call.linked_run.as_deref(), call.linked_instance.as_deref()) else {
            return Ok(None);
        };
        Ok(Self::query(TARGET_RUN_SQL).bind(run).bind(call.target_namespace.as_deref().unwrap_or_default()).bind(instance)
            .fetch_optional(&mut **tx).await?)
    }

    /// `ServiceOperationCancellation::unsupportedReason`: the first open sync
    /// call that cannot carry a cancellation request whose root is
    /// `incoming_root`, with the reason. A run without one pays one indexed
    /// history read.
    pub(crate) async fn nexus_cancellation_unsupported(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        incoming_root: Option<&str>,
    ) -> Result<Option<Value>> {
        let run_id = DB::string(run, "id")?;
        let admissions = Self::caller_admissions(tx, &run_id).await?;
        let namespace = DB::optional_string(run, "namespace")?.unwrap_or_else(|| "default".into());
        let instance = DB::string(run, "workflow_instance_id")?;
        for (_, payload) in admissions.open_sync(false) {
            let call = Self::caller_call(tx, run, payload).await?;
            let mut binding = Value::Null;
            let reason = match &call {
                Err(reason) => Some(*reason),
                Ok(call) => {
                    binding = json!(call.binding_kind);
                    match Self::linked_target(tx, call).await? {
                        // Native has no undispatched call a cancellation can win.
                        None => Some(OWNER_UNAVAILABLE),
                        Some(target) => {
                            let target_ids = (DB::optional_string(&target, "namespace")?.unwrap_or_default(),
                                DB::string(&target, "workflow_instance_id")?, DB::string(&target, "id")?);
                            let mut reason = ownership_failure(call, (&namespace, &instance, &run_id),
                                (&target_ids.0, &target_ids.1, &target_ids.2), &admissions);
                            if reason.is_none() && open_status(&DB::string(&target, "status")?)
                                && DB::optional_string(&target, "cancellation_request_command_id")?.is_some()
                            {
                                let existing = Self::current_cancellation_context(tx, &target_ids.2).await?.unwrap_or(Value::Null);
                                if existing["root_request_id"].as_str() != incoming_root {
                                    reason = Some("nexus_cancellation_target_root_conflict");
                                }
                            }
                            reason
                        }
                    }
                }
            };
            if let Some(reason) = reason {
                return Ok(Some(json!({"required_capability": NEXUS_CAPABILITY, "call_kind": "service_operation",
                    "sequence": payload["sequence"], "service_call_id": payload["service_call_id"], "binding_kind": binding,
                    "unavailable_reason": reason})));
            }
        }
        Ok(None)
    }

    /// The Server's `NexusCooperativeCancellationPolicy::claimSupportsCancellation`.
    pub(crate) fn claim_supports_nexus_cancellation(task: &DB::Row) -> Result<bool> {
        if !Self::claim_supports_cancellation(task)? {
            return Ok(false);
        }
        let payload = DB::document_row(task, "payload")?;
        Ok(payload[CLAIM_KEY]["capabilities"].as_array().is_some_and(|items| items.iter().any(|item| item == NEXUS_CAPABILITY)))
    }

    async fn queue_workers(&self, tx: &mut Transaction<'_, DB>, namespace: &str, queue: &str) -> Result<Vec<Worker>> {
        let mut workers = Vec::new();
        for row in Self::query(QUEUE_WORKERS_SQL).bind(namespace).bind(queue).fetch_all(&mut **tx).await? {
            let capabilities = DB::optional_document_row(&row, "capabilities")?;
            workers.push(Worker {
                worker_id: DB::string(&row, "worker_id")?,
                fresh: WorkerPollFence::fresh::<DB>(&row, self.worker_stale_after_seconds)?,
                build_id: DB::optional_string(&row, "build_id")?,
                types: string_list(DB::optional_document_row(&row, "supported_workflow_types")?),
                capabilities: string_list(capabilities.clone()),
                fingerprints: DB::optional_document_row(&row, "workflow_definition_fingerprints")?.unwrap_or(Value::Null),
                view: json!({"worker_id": DB::string(&row, "worker_id")?, "runtime": DB::optional_string(&row, "runtime")?,
                    "sdk_version": DB::optional_string(&row, "sdk_version")?, "build_id": DB::optional_string(&row, "build_id")?,
                    "capabilities": capabilities.unwrap_or(json!([]))}),
            });
        }
        Ok(workers)
    }

    fn claim_view(claim: &DB::Row) -> Result<Value> {
        let payload = DB::optional_document_row(claim, "payload")?.unwrap_or(Value::Null);
        let snapshot = &payload[CLAIM_KEY];
        Ok(json!({"task_id": DB::string(claim, "id")?, "workflow_task_attempt": DB::number(claim, "attempt_count")?,
            "worker_id": DB::optional_string(claim, "lease_owner")?, "protocol_version": snapshot["protocol_version"],
            "capabilities": if snapshot["capabilities"].is_array() { snapshot["capabilities"].clone() } else { json!([]) }}))
    }

    /// The Server's `NexusCooperativeCancellationPolicy::requestUnavailable`,
    /// before a root request is recorded for a caller with an open sync call:
    /// the call must carry the request, its target must have a worker that
    /// can take it, and the caller's claims or workers must take a Nexus
    /// delivery. Returns the refusal's status and body.
    pub(crate) async fn nexus_request_unavailable(&self, tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<Option<(StatusCode, Value)>> {
        let run_id = DB::string(run, "id")?;
        let admissions = Self::caller_admissions(tx, &run_id).await?;
        let pending: Vec<Value> = admissions.open_sync(true).into_iter().map(|(_, payload)| {
            let mut view = serde_json::Map::new();
            for key in ["sequence", "service_call_id", "endpoint_name", "service_name", "operation_name", "resolved_binding_kind"] {
                if let Some(value) = payload.get(key) {
                    view.insert(key.into(), value.clone());
                }
            }
            Value::Object(view)
        }).collect();
        let Some(first) = pending.first().cloned() else {
            return Ok(None);
        };
        let mut unavailable: Vec<String> = Vec::new();
        if let Some(diagnostic) = Self::nexus_cancellation_unsupported(tx, run, None).await? {
            unavailable.push(diagnostic["unavailable_reason"].as_str().unwrap_or(OWNER_UNAVAILABLE).to_owned());
        }
        if unavailable.is_empty() {
            for call in &pending {
                let bound = match Self::caller_call(tx, run, call).await? {
                    Ok(bound) => bound,
                    Err(_) => {
                        unavailable.push(OWNER_UNAVAILABLE.into());
                        break;
                    }
                };
                let instance = Self::query(TARGET_INSTANCE_SQL).bind(bound.linked_instance.as_deref().unwrap_or_default())
                    .bind(bound.target_namespace.as_deref().unwrap_or_default()).fetch_optional(&mut **tx).await?;
                let target = Self::linked_target(tx, &bound).await?;
                let (Some(instance), Some(target)) = (instance, target) else {
                    unavailable.push(OWNER_UNAVAILABLE.into());
                    break;
                };
                let open = open_status(&DB::string(&target, "status")?);
                if open && DB::string(&instance, "current_run_id")? != DB::string(&target, "id")? {
                    unavailable.push(OWNER_UNAVAILABLE.into());
                    break;
                }
                if open && let Some(mut diagnostic) = self.nexus_target_unavailable(tx, &target).await? {
                    let status = if diagnostic["retryable"] == true { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::CONFLICT };
                    diagnostic["call_kind"] = json!("service_operation");
                    diagnostic["service_call"] = call.clone();
                    return Ok(Some((status, diagnostic)));
                }
            }
        }
        let mut claims = Vec::new();
        for claim in Self::query(LIVE_CLAIMS_SQL).bind(&run_id).bind(DB::bind_time(crate::runtime::store::now())).fetch_all(&mut **tx).await? {
            if !Self::claim_supports_nexus_cancellation(&claim)? {
                unavailable.push("active_claim_nexus_cancellation".into());
            }
            claims.push(Self::claim_view(&claim)?);
        }
        let kind = DB::string(run, "workflow_type")?;
        let compatibility = DB::optional_string(run, "compatibility")?;
        let namespace = DB::optional_string(run, "namespace")?.unwrap_or_else(|| "default".into());
        let workers: Vec<Worker> = self.queue_workers(tx, &namespace, &DB::string(run, "queue")?).await?
            .into_iter().filter(|worker| worker.fresh && worker.types.contains(&kind)).collect();
        let capable = workers.iter().any(|worker| worker.capabilities.iter().any(|item| item == COOPERATIVE_CAPABILITY)
            && worker.capabilities.iter().any(|item| item == NEXUS_CAPABILITY)
            && (compatibility.is_none() || worker.build_id == compatibility));
        if claims.is_empty() && !capable {
            unavailable.push("capable_workflow_worker_unavailable".into());
        }
        if unavailable.is_empty() {
            return Ok(None);
        }
        let mut seen = Vec::new();
        unavailable.retain(|reason| if seen.contains(reason) { false } else { seen.push(reason.clone()); true });
        Ok(Some((StatusCode::CONFLICT, json!({"reason": NOT_SUPPORTED,
            "required_capabilities": [COOPERATIVE_CAPABILITY, NEXUS_CAPABILITY], "minimum_protocol_version": MINIMUM_PROTOCOL_VERSION,
            "call_kind": "service_operation", "service_call": first, "unavailable": unavailable, "active_claims": claims,
            "available_workers": workers.iter().map(|worker| worker.view.clone()).collect::<Vec<_>>()}))))
    }

    /// The Server's `NexusCooperativeCancellationPolicy::targetUnavailable`:
    /// an open target takes the request only through a claim that supports
    /// cooperative cancellation (and the Nexus capability when it waits on a
    /// call of its own), or, with no claim, a fresh matching worker that
    /// advertises them. No matching worker at all is retryable.
    async fn nexus_target_unavailable(&self, tx: &mut Transaction<'_, DB>, target: &DB::Row) -> Result<Option<Value>> {
        let run_id = DB::string(target, "id")?;
        let nexus = !Self::caller_admissions(tx, &run_id).await?.open_sync(true).is_empty();
        let required: Vec<&str> = if nexus { vec![COOPERATIVE_CAPABILITY, NEXUS_CAPABILITY] } else { vec![COOPERATIVE_CAPABILITY] };
        let namespace = DB::optional_string(target, "namespace")?.unwrap_or_else(|| "default".into());
        let queue = DB::string(target, "queue")?;
        let kind = DB::string(target, "workflow_type")?;
        let compatibility = DB::optional_string(target, "compatibility")?.filter(|build| !build.is_empty());
        let workers = self.queue_workers(tx, &namespace, &queue).await?;
        let mut unavailable: Vec<&str> = Vec::new();
        let mut claims = Vec::new();
        let mut retryable = true;
        let live = Self::query(LIVE_CLAIMS_SQL).bind(&run_id).bind(DB::bind_time(crate::runtime::store::now())).fetch_all(&mut **tx).await?;
        for claim in &live {
            let supported = if nexus { Self::claim_supports_nexus_cancellation(claim)? } else { Self::claim_supports_cancellation(claim)? };
            let owner = DB::optional_string(claim, "lease_owner")?;
            let worker = workers.iter().find(|worker| Some(&worker.worker_id) == owner.as_ref());
            if !supported {
                unavailable.push("target_active_claim_cancellation_not_supported");
                retryable = false;
            } else if !worker.is_some_and(|worker| worker.fresh) {
                unavailable.push("target_active_claim_incarnation_unavailable");
            }
            claims.push(Self::claim_view(claim)?);
        }
        let pinned = match Self::query(STARTED_SQL).bind(&run_id).fetch_optional(&mut **tx).await? {
            Some(row) => {
                let started = DB::document_row(&row, "payload")?;
                (started["workflow_definition_fingerprint_source"] == "worker")
                    .then(|| started["workflow_definition_fingerprint"].as_str().map(|text| text.trim().to_owned()).unwrap_or_default())
            }
            None => None,
        };
        let matching: Vec<&Worker> = workers.iter().filter(|worker| worker.fresh && worker.types.contains(&kind)
            && (compatibility.is_none() || worker.build_id == compatibility)
            && pinned.as_ref().is_none_or(|recorded| !recorded.is_empty()
                && at(&worker.fingerprints, &kind).as_str().is_some_and(|advertised| advertised.trim() == recorded)))
            .collect();
        if live.is_empty() && !matching.iter().any(|worker| required.iter().all(|capability| worker.capabilities.iter().any(|item| item == capability))) {
            retryable = matching.is_empty();
            unavailable.push(if retryable { "target_matching_worker_unavailable" } else { "target_worker_cancellation_not_supported" });
        }
        if unavailable.is_empty() {
            return Ok(None);
        }
        unavailable.dedup();
        Ok(Some(json!({"reason": if retryable { "nexus_cooperative_cancellation_temporarily_unavailable" } else { NOT_SUPPORTED },
            "retryable": retryable, "required_capabilities": required, "minimum_protocol_version": MINIMUM_PROTOCOL_VERSION,
            "target": {"namespace": namespace, "workflow_id": DB::string(target, "workflow_instance_id")?, "run_id": run_id,
                "task_queue": queue, "workflow_type": kind, "build_id": DB::optional_string(target, "compatibility")?},
            "unavailable": unavailable, "active_claims": claims,
            "available_workers": matching.iter().map(|worker| worker.view.clone()).collect::<Vec<_>>()})))
    }

    /// `ServiceOperationCancellation::validateBoundary`: a delivery held
    /// for a call resumes only at that call, or at the selection handle that
    /// held it (`held_member`), under the same request, and while the call
    /// still links the same target.
    pub(crate) async fn service_wait_boundary(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        request_id: &str,
        sequence: i64,
        call_kind: &str,
        operation_sequence: Option<i64>,
        operation_span: i64,
    ) -> Result<Option<&'static str>> {
        let run_id = DB::string(run, "id")?;
        let mut waits = Vec::new();
        for row in Self::query(HELD_TASKS_SQL).bind(&run_id).fetch_all(&mut **tx).await? {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            if payload[SERVICE_WAIT]["request_id"] == request_id {
                waits.push(payload[SERVICE_WAIT].clone());
            }
        }
        if waits.is_empty() {
            return Ok(None);
        }
        let context = Self::current_cancellation_context(tx, &run_id).await?;
        for wait in waits {
            if !context.as_ref().is_some_and(|context| wait["root_request_id"] == context["root_request_id"]
                && wait["cleanup_deadline_at"] == context["cleanup_deadline_at"])
            {
                return Ok(Some("cancellation_wait_context_mismatch"));
            }
            let Some(member) = held_member(&wait, sequence, call_kind, operation_sequence, operation_span) else {
                return Ok(Some("cancellation_wait_boundary_mismatch"));
            };
            let admissions = Self::caller_admissions(tx, &run_id).await?;
            let call = match admissions.at(member) {
                Some((_, admission)) => Self::caller_call(tx, run, admission).await?.ok(),
                None => None,
            };
            if !call.is_some_and(|call| wait["service_call_id"] == call.id.as_str()
                && wait["target_workflow_instance_id"].as_str() == call.linked_instance.as_deref()
                && wait["target_workflow_run_id"].as_str() == call.linked_run.as_deref())
            {
                return Ok(Some("cancellation_wait_target_mismatch"));
            }
        }
        Ok(None)
    }

    /// `ServiceOperationCancellation::prepare`, under the caller's lock with
    /// the delivery's claim: the target run the call started is asked to
    /// cancel under the caller's root request and budget. Returns the wait
    /// the delivery holds while the call is open, `Ok(None)` when it is
    /// delivered now, or the `nexus_cancellation_*` reason it is refused
    /// with.
    pub(crate) async fn prepare_service_operation_cancellation(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        request_id: &str,
        caller_context: &Value,
        sequence: i64,
        codec: Arc<Semaphore>,
    ) -> Result<std::result::Result<Option<Value>, String>> {
        let run_id = DB::string(run, "id")?;
        let admissions = Self::caller_admissions(tx, &run_id).await?;
        // Cancellation wins before admission: nothing was started.
        let Some((_, admission)) = admissions.at(sequence) else {
            return Ok(Ok(None));
        };
        let call = match Self::caller_call(tx, run, admission).await? {
            Ok(call) => call,
            Err(reason) => return Ok(Err(reason.into())),
        };
        // A call that already closed resolves the boundary as it is.
        if call.is_terminal() {
            return Ok(Ok(None));
        }
        let Some(target) = Self::linked_target(tx, &call).await?.filter(|_| caller_context.is_object()) else {
            return Ok(Err(OWNER_UNAVAILABLE.into()));
        };
        let namespace = DB::optional_string(run, "namespace")?.unwrap_or_else(|| "default".into());
        let target_ids = (DB::optional_string(&target, "namespace")?.unwrap_or_default(),
            DB::string(&target, "workflow_instance_id")?, DB::string(&target, "id")?);
        if let Some(reason) = ownership_failure(&call, (&namespace, &DB::string(run, "workflow_instance_id")?, &run_id),
            (&target_ids.0, &target_ids.1, &target_ids.2), &admissions)
        {
            return Ok(Err(reason.into()));
        }
        if open_status(&DB::string(&target, "status")?) {
            // `ServiceCallCancellationOrigin::forTarget`.
            let cycle = caller_context["lineage"].as_array()
                .is_some_and(|lineage| lineage.iter().any(|entry| entry["workflow_run_id"] == target_ids.2.as_str()));
            if cycle {
                return Ok(Err("nexus_cancellation_target_request_refused:nexus_cancellation_lineage_cycle".into()));
            }
            let boundary = ChildBoundary { child_instance: target_ids.1.clone(), child_run: target_ids.2.clone(), policy: "service_call".into() };
            let outcome = Self::request_child_cancellation_from_parent(tx, &boundary, caller_context, None, codec).await?;
            if let Some(rejection) = outcome.rejection {
                return Ok(Err(format!("nexus_cancellation_target_request_refused:{rejection}")));
            }
        }
        let target_context = Self::current_cancellation_context(tx, &target_ids.2).await?.unwrap_or(Value::Null);
        if target_context["root_request_id"] != caller_context["root_request_id"]
            || target_context["cleanup_deadline_at"] != caller_context["cleanup_deadline_at"]
        {
            return Ok(Err("nexus_cancellation_target_context_mismatch".into()));
        }
        let call = Self::query(super::handlers::CALL_SQL).bind(call.id.as_str()).fetch_one(&mut **tx).await?;
        let call = Self::service_call_row(&call)?;
        let target = Self::query(TARGET_RUN_SQL).bind(target_ids.2.as_str()).bind(target_ids.0.as_str()).bind(target_ids.1.as_str())
            .fetch_one(&mut **tx).await?;
        if !open_status(&DB::string(&target, "status")?) && call.is_terminal() {
            return Ok(Ok(None));
        }
        Ok(Ok(Some(json!({"request_id": request_id, "root_request_id": caller_context["root_request_id"],
            "cleanup_deadline_at": caller_context["cleanup_deadline_at"], "sequence": sequence, "service_call_id": call.id,
            "target_workflow_instance_id": target_ids.1, "target_workflow_run_id": target_ids.2}))))
    }

    /// `LinkedServiceCallCloser::advanceForContinuation`, in the
    /// continue-as-new's transaction: each open `workflow_run` call linked to
    /// the continued run moves to its successor. A call past its deadline
    /// times out instead, and its caller receives the outcome. One indexed
    /// read when no call is linked.
    pub(crate) async fn advance_service_calls_for_continuation(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        next: &str,
        event_id: &str,
        at_time: DateTime<Utc>,
    ) -> Result<()> {
        let run_id = DB::string(run, "id")?;
        let namespace = DB::optional_string(run, "namespace")?.unwrap_or_else(|| "default".into());
        let instance = DB::string(run, "workflow_instance_id")?;
        for row in Self::query(CONTINUED_CALLS_SQL).bind(&run_id).fetch_all(&mut **tx).await? {
            let mut call = Self::service_call_row(&row)?;
            if call.target_namespace.as_deref() != Some(namespace.as_str()) || call.linked_instance.as_deref() != Some(instance.as_str()) {
                continue;
            }
            if call.expire(at_time) {
                Self::save_service_call(&mut **tx, &mut call).await?;
                Self::deliver_service_call(tx, &call).await?;
                continue;
            }
            let mut metadata = array_value(&call.metadata);
            if at(&metadata, "linked_initial_workflow_run_id").is_null() {
                metadata = merge_policy(&[&metadata, &json!({"linked_initial_workflow_run_id": run_id})]);
            }
            metadata = merge_policy(&[&metadata, &json!({"linked_continuation_event_id": event_id})]);
            call.metadata = php_document(metadata);
            call.linked_run = Some(next.to_owned());
            call.target_reference = Some(next.to_owned());
            Self::save_service_call(&mut **tx, &mut call).await?;
        }
        Ok(())
    }

    /// `cancelCall`'s propagation: the linked workflow is cancelled in the
    /// target namespace, as `DefaultWorkflowControlPlane::cancel` cancels an
    /// instance's current run, with the call's reason or
    /// `service_call_cancelled`. Returns the public result the call records
    /// as `metadata.linked_cancel`.
    pub(crate) async fn cancel_linked_workflow(&self, tx: &mut Transaction<'_, DB>, call: &Call, reason: Option<&str>) -> Result<Value> {
        let instance = call.linked_instance.clone().unwrap_or_default();
        let reason = reason.unwrap_or("service_call_cancelled").to_owned();
        let blob = crate::runtime::cooperative::encode_command_now(json!({"reason": reason}))?;
        let target = self.in_namespace(call.target_namespace.as_deref().unwrap_or("default"));
        let answer = target.close_workflow_in(tx, crate::runtime::cancellation::TerminalCommand::Cancel, &instance, None,
            Some(reason), Some(blob), Some(control_plane_context())).await;
        let (status, mut result) = match answer {
            Ok(answer) => answer,
            Err(RuntimeError::Refused { status, reason }) if status.is_client_error() => {
                return Ok(json!({"accepted": false, "workflow_instance_id": instance, "workflow_id": instance,
                    "workflow_command_id": null, "reason": reason, "status": status.as_u16()}));
            }
            Err(RuntimeError::Protocol { status, response }) if status.is_client_error() => (status, response),
            Err(error) => return Err(error),
        };
        let accepted = status == StatusCode::OK;
        let command_reason = result["reason"].clone();
        let rejection = result["rejection_reason"].clone();
        for (key, value) in [("accepted", json!(accepted)), ("workflow_instance_id", json!(instance)),
            ("workflow_command_id", result["command_id"].clone()), ("command_reason", command_reason),
            ("reason", if accepted { Value::Null } else { rejection }), ("status", json!(status.as_u16()))]
        {
            result[key] = value;
        }
        for key in ["result", "result_envelope", "payload", "payload_blob", "arguments"] {
            if let Value::Object(fields) = &mut result {
                fields.remove(key);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend::Backend;

    #[test]
    fn mysql_converts_the_cancellation_statements() {
        for (sql, positions) in [(CALLER_EVENTS_SQL, 1), (CALLER_CALL_SQL, 4), (TARGET_RUN_SQL, 3), (TARGET_INSTANCE_SQL, 2),
            (LIVE_CLAIMS_SQL, 2), (QUEUE_WORKERS_SQL, 2), (STARTED_SQL, 1), (HELD_TASKS_SQL, 1), (CONTINUED_CALLS_SQL, 1),
            (REPLAY_EVENTS_SQL, 1)]
        {
            assert_eq!(sqlx::MySql::statement(sql).matches('?').count(), positions, "{sql}");
        }
    }

    #[test]
    fn a_requested_cancellation_needs_the_nexus_capability_while_a_sync_call_is_open_or_resolved_after_it() {
        let started = |sequence: i64, call: i64, mode: &str, wait: &str| (sequence, "ServiceCallStarted".to_owned(),
            json!({"sequence": call, "operation_mode": mode, "wait_for": wait}));
        let closed = |sequence: i64, call: i64| (sequence, "ServiceCallCompleted".to_owned(), json!({"sequence": call}));
        let requested = |sequence: i64, command: &str| (sequence, "CooperativeCancellationRequested".to_owned(),
            json!({"workflow_command_id": command}));
        // No service call: nothing to gate.
        assert!(!requires_capability_for_replay(&[requested(3, "req")], "req", None));
        // An open sync call that waits for completion.
        assert!(requires_capability_for_replay(&[started(4, 1, "sync", "completed"), requested(5, "req")], "req", None));
        // An async call, or one that waits only for acceptance, carries nothing.
        assert!(!requires_capability_for_replay(&[started(4, 1, "async", "completed"), requested(5, "req")], "req", None));
        assert!(!requires_capability_for_replay(&[started(4, 1, "sync", "accepted"), requested(5, "req")], "req", None));
        // Resolved before the request: replayable without it.
        assert!(!requires_capability_for_replay(&[started(4, 1, "sync", "completed"), closed(5, 1), requested(6, "req")], "req", None));
        // Resolved after the request and not yet delivered.
        let after = [started(4, 1, "sync", "completed"), requested(5, "req"), closed(6, 1)];
        assert!(requires_capability_for_replay(&after, "req", None));
        assert!(!requires_capability_for_replay(&after, "req", Some(2)));
        // Another request's event does not place this one.
        assert!(requires_capability_for_replay(&[started(4, 1, "sync", "completed"), closed(5, 1), requested(6, "other")], "req", None));
        // A delivery at a service call always needs it.
        let delivered = (7, "CooperativeCancellationDelivered".to_owned(), json!({"call_kind": "service_operation"}));
        assert!(requires_capability_for_replay(&[started(4, 1, "sync", "completed"), closed(5, 1), requested(6, "req"), delivered],
            "req", Some(1)));
        // The worker side: cooperative cancellation at 1.20 and the Nexus capability.
        assert!(supports(&json!(["cooperative_cancellation", NEXUS_CAPABILITY]), "1.20"));
        assert!(!supports(&json!(["cooperative_cancellation"]), "1.20"));
        assert!(!supports(&json!(["cooperative_cancellation", NEXUS_CAPABILITY]), "1.19"));
    }

    #[test]
    fn a_held_service_wait_resumes_only_at_the_boundary_that_held_it() {
        // Held by a delivery at the call: only that call resumes it.
        let at_call = json!({"request_id": "req", "sequence": 1, "service_call_id": "call"});
        assert_eq!(held_member(&at_call, 1, "service_operation", None, 1), Some(1));
        assert_eq!(held_member(&at_call, 2, "service_operation", None, 1), None);
        assert_eq!(held_member(&at_call, 2, "selection_handle", Some(1), 1), None);
        // Held by a selection handle over the call (slice 8): only the same
        // handle resumes it, and it resumes the call's sequence.
        let mut at_handle = at_call.clone();
        at_handle["boundary"] = held_boundary(2, "selection_handle", Some(1), 1);
        assert_eq!(held_member(&at_handle, 2, "selection_handle", Some(1), 1), Some(1));
        assert_eq!(held_member(&at_handle, 1, "service_operation", None, 1), None);
        assert_eq!(held_member(&at_handle, 3, "selection_handle", Some(1), 1), None);
        assert_eq!(held_member(&at_handle, 2, "selection_handle", Some(1), 2), None);
        assert_eq!(held_member(&at_handle, 2, "parallel", None, 1), None);
        // A wait from before slice 8 carries no boundary.
        let mut unbound = at_call.clone();
        unbound["boundary"] = Value::Null;
        assert_eq!(held_member(&unbound, 1, "service_operation", None, 1), Some(1));
    }

    #[test]
    fn only_an_owned_started_call_under_a_propagating_policy_carries_a_cancellation() {
        let admissions = Admissions {
            events: vec![("ServiceCallStarted".into(), json!({"sequence": 1, "service_call_id": "call", "operation_mode": "sync", "wait_for": "completed"})),
                ("ServiceCallStarted".into(), json!({"sequence": 2, "service_call_id": "other", "operation_mode": "async", "wait_for": "completed"}))],
            resolved: vec![],
        };
        assert_eq!(admissions.open_sync(true).len(), 1);
        let call = Call { id: "call".into(), binding_kind: Some("workflow_run".into()), caller_namespace: Some("default".into()),
            caller_instance: Some("caller".into()), caller_run: Some("caller-run".into()), target_namespace: Some("billing".into()),
            linked_instance: Some("target".into()), linked_run: Some("target-run".into()),
            cancellation_policy: json!({"allow_cancel": true, "propagate_to_linked_workflow": true}),
            metadata: json!({"control_plane": {"started": true, "outcome": "started_new", "workflow_instance_id": "target",
                "workflow_run_id": "target-run"}}), ..Call::default() };
        let check = |call: &Call| ownership_failure(call, ("default", "caller", "caller-run"), ("billing", "target", "target-run"), &admissions);
        assert_eq!(check(&call), None);
        let mut moved = call.clone();
        moved.linked_run = Some("successor".into());
        assert_eq!(ownership_failure(&moved, ("default", "caller", "caller-run"), ("billing", "target", "successor"), &admissions),
            Some("nexus_cancellation_target_not_created_by_call"));
        let mut kept = call.clone();
        kept.cancellation_policy = json!({"allow_cancel": true});
        assert_eq!(check(&kept), Some("nexus_cancellation_binding_or_policy_not_supported"));
        let mut signal = call.clone();
        signal.binding_kind = Some("workflow_signal".into());
        assert_eq!(check(&signal), Some("nexus_cancellation_binding_or_policy_not_supported"));
        assert!(waits_for_completion("ServiceOperationScheduled", &json!({"workflow_resume_on_admission": false})));
        assert!(!waits_for_completion("ServiceCallStarted", &json!({"wait_for": "accepted"})));
    }
}
