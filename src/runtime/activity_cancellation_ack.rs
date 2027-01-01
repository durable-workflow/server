//! An activity worker's stop acknowledgement after a cooperative
//! cancellation reached its attempt, as published Server 2.11 serves it
//! (`ActivityTaskController::acknowledgeCancellation` over Workflow 2.10's
//! `ActivityCancellationAcknowledgement::recordStopped`), and the receipt
//! the status route shows for it. An acknowledgement records one event with
//! the stop's evidence; it never changes the attempt, its lease or the
//! cleanup deadline, and a repeat returns the original event.
use super::activity_lease_renewal::{micros, worker};
use super::validation::{self, Rule};
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    store::{capabilities_slot, now},
};
use axum::http::StatusCode;
use serde_json::{Value, json};

/// Published PHP's validation rules for the request, in their order.
const RULES: &validation::Rules = &[
    ("activity_attempt_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("request_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
];

const REMEDIATION: &str = "Use a runtime with activity stop acknowledgements and an original claim from a cooperative worker on protocol 1.20 or newer.";

store_methods! {
    pub(crate) async fn acknowledge_activity_cancellation(&self, task_id: &str, body: Value) -> Result<Value> {
        let body = validation::request_fields(body.clone());
        if let Err(RuntimeError::Protocol { status, response }) = validation::validate(&body, RULES) {
            return Err(worker(status, response));
        }
        let attempt_id = body["activity_attempt_id"].as_str().unwrap_or_default();
        let owner = body["lease_owner"].as_str().unwrap_or_default();
        let request_id = body["request_id"].as_str().unwrap_or_default();
        let refusal = |status, error: &str, reason: &str| {
            worker(status, json!({"task_id":task_id,"activity_attempt_id":attempt_id,"error":error,"reason":reason}))
        };
        let outcome = |acknowledged: bool, duplicate: bool, reason: Option<&str>, event: Option<String>| {
            json!({"task_id":task_id,"activity_attempt_id":attempt_id,"lease_owner":owner,"request_id":request_id,
                "acknowledged":acknowledged,"duplicate":duplicate,"reason":reason,"history_event_id":event,
                "heartbeat_recorded":false})
        };
        // PHP answers a refusal of the recorder with 404 only for a missing
        // attempt, otherwise 409.
        let refused = |reason: &'static str| {
            let status = if reason == "activity_attempt_not_found" { StatusCode::NOT_FOUND } else { StatusCode::CONFLICT };
            worker(status, outcome(false, false, Some(reason), None))
        };
        let mut tx = self.begin().await?;
        // PHP's ownership guard, in its order: the task in this namespace,
        // then the attempt by its identity, its task and its owner.
        let task = Self::query("SELECT id FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "Activity task not found.", "task_not_found"))?;
        let Some(rows) = Self::attempt_rows(&mut tx, attempt_id).await? else {
            return Err(refusal(StatusCode::NOT_FOUND, "Activity attempt not found.", "attempt_not_found"));
        };
        let observed = self.attempt_status(attempt_id, &rows, None)?;
        if observed["workflow_task_id"].as_str() != Some(DB::string(&task, "id")?.as_str()) {
            return Err(refusal(StatusCode::CONFLICT, "Activity attempt is not leased for this task.", "task_mismatch"));
        }
        if observed["lease_owner"].as_str() != Some(owner) {
            let mut error = json!({"task_id":task_id,"activity_attempt_id":attempt_id,
                "error":"Activity attempt lease is owned by another worker.","reason":"lease_owner_mismatch"});
            error["lease_owner"] = observed["lease_owner"].clone();
            return Err(worker(StatusCode::CONFLICT, error));
        }
        Self::verify_activity_credential(&mut tx, self.namespace.as_ref(), task_id, owner, &body).await?;
        let (Some(activity), Some(run), Some(task)) = (&rows.activity, &rows.run, &rows.task) else {
            return Err(refused("activity_attempt_not_found"));
        };
        // The original claim must come from a cooperative worker on 1.20,
        // checked before the request or its delivery.
        if !Self::claim_supports_cancellation(task)? {
            return Err(worker(StatusCode::CONFLICT, json!({"acknowledged":false,
                "reason":"activity_cancellation_acknowledgement_not_supported","required_capability":"cooperative_cancellation",
                "minimum_protocol_version":"1.20","worker_id":owner,"unavailable":["worker_claim_capability"],
                "remediation":REMEDIATION})));
        }
        let run_id = DB::string(run, "id")?;
        let execution_id = DB::string(activity, "id")?;
        // `recordStopped`'s fence: the execution's current attempt, on this
        // run, leased to this owner on both the attempt and its task.
        if DB::optional_string(activity, "current_attempt_id")?.as_deref() != Some(attempt_id)
            || DB::string(activity, "workflow_run_id")? != run_id
            || DB::string(task, "workflow_run_id")? != run_id
            || DB::optional_string(&rows.attempt, "lease_owner")?.as_deref() != Some(owner)
            || DB::optional_string(task, "lease_owner")?.as_deref() != Some(owner)
        {
            return Err(refused("activity_cancellation_acknowledgement_fence_mismatch"));
        }
        // The run's request, or a scope request the run recorded.
        let (run_row, facts) = Self::scope_run(&mut tx, &run_id).await?;
        let events = Self::scope_events(&mut tx, &run_id).await?;
        if facts.request_id.as_deref() != Some(request_id)
            && !events.iter().any(|event| event.kind == "CancellationScopeRequested" && event.payload["request_id"] == request_id)
        {
            return Err(refused("cancellation_request_mismatch"));
        }
        let Some((cancellation_event, cancellation)) =
            Self::activity_cancellation_event(&mut tx, &run_id, request_id, &execution_id, attempt_id).await?
        else {
            return Err(refused("activity_cancellation_not_recorded"));
        };
        let snapshot = &cancellation["activity_attempt"];
        if snapshot["id"] != attempt_id || snapshot["status"] != "cancelled" || snapshot["lease_owner"] != owner
            || snapshot["task_id"] != task_id || snapshot["activity_execution_id"] != execution_id.as_str()
        {
            return Err(refused("activity_cancellation_snapshot_mismatch"));
        }
        // `ActivityCancellationContext::forEvent`: a scoped fence's accepted
        // scope context, or the run request's.
        let Some(context) = events.iter().find(|event| event.id == cancellation_event)
            .and_then(|event| Some((super::cancellation_scopes::cancellation_facts(&events, &facts, event)?,
                super::cancellation_scopes::stop_deadline(&events, &facts, event)?)))
            .filter(|((request, _, _), _)| request == request_id)
            .and_then(|((_, root_request_id, deadline), ends)| Some(CooperativeContext { root_request_id, ends,
                deadline: chrono::DateTime::parse_from_rfc3339(&deadline).ok()?.with_timezone(&chrono::Utc) }))
        else {
            return Err(refused("cancellation_context_not_recorded"));
        };
        if let Some((event, _)) = Self::acknowledgement_event(&mut tx, &run_id, &cancellation_event, attempt_id).await? {
            tx.commit().await?;
            return Ok(with_protocol(outcome(true, true, None, Some(event))));
        }
        if DB::string(&rows.attempt, "status")? != "cancelled" || DB::string(activity, "status")? != "cancelled"
            || DB::string(task, "status")? != "cancelled"
        {
            return Err(refused("activity_cancellation_not_fenced"));
        }
        let received = now();
        let at = Self::event_time(&mut tx, &run_id, received).await?;
        let acknowledged_at = micros(at);
        let mut payload = json!({"sequence":DB::number(activity,"sequence")?,"activity_execution_id":execution_id,
            "activity_attempt_id":attempt_id,"lease_owner":owner,"cancellation_history_event_id":cancellation_event,
            "request_id":request_id,"root_request_id":context.root_request_id,"cleanup_deadline_at":micros(context.deadline),
            "callback_state":"stopped","evidence_source":"activity_worker","acknowledged_at":acknowledged_at,
            "cleanup_ends_at":micros(context.ends),"received_after_deadline":received >= context.ends});
        payload["task"] = Self::task_snapshot(task)?;
        Self::append_by_command_id(&mut tx, &run_id, "ActivityCancellationAcknowledged", payload, Some(task_id), request_id).await?;
        Self::query("UPDATE workflow_runs SET last_progress_at=$1 WHERE id=$2")
            .bind(DB::bind_time(at)).bind(&run_id).execute(&mut *tx).await?;
        let event = Self::query("SELECT h.id FROM workflow_history_events h JOIN workflow_runs r ON r.id=h.workflow_run_id AND r.last_history_sequence=h.sequence WHERE h.workflow_run_id=$1")
            .bind(&run_id).fetch_one(&mut *tx).await?;
        let event = DB::string(&event, "id")?;
        Self::stop_wait_ended(&mut tx, attempt_id).await?;
        let resumed = Self::resume_after_stop(&mut tx, &run_row, &facts, request_id, &execution_id, &event).await?;
        tx.summary_changed(&run_id);
        tx.commit().await?;
        if resumed {
            self.wake.notify_waiters();
        }
        Ok(with_protocol(outcome(true, false, None, Some(event))))
    }

    /// A whole-run delivery held for this stop resumes (Server #958), and so
    /// does a scope's (Server #1946), also once its cleanup time is over
    /// (Server #1991).
    pub(super) async fn resume_after_stop(tx: &mut Transaction<'_, DB>, run: &DB::Row, facts: &super::cancellation_scopes::RunFacts, request_id: &str,
        execution_id: &str, event: &str) -> Result<bool>
    {
        if facts.request_id.as_deref() == Some(request_id) {
            return Self::resume_activity_cancellation_wait(tx, &DB::string(run, "id")?, request_id, execution_id, event).await;
        }
        Ok(Self::resume_scope_activity_wait(tx, run, facts, request_id, execution_id, event).await?
            || Self::resume_overdue_scope_delivery(tx, &DB::string(run, "id")?).await?.0)
    }

    /// Server #1991, #2165: a `complete` or `fail` that the attempt's original
    /// owner reports after the run's or a scope's cancellation cancelled the
    /// attempt under `wait_cancellation_completed` shows that the activity
    /// has stopped. The result itself stays refused (409 `stale_attempt`),
    /// but the stop is recorded once, as `ActivityCancellationAcknowledged` with
    /// `evidence_source: activity_result`, and wakes the held delivery as a
    /// late acknowledgement does. A worker that never observed the
    /// cancellation, or cannot acknowledge one, still releases the workflow. A
    /// later acknowledgement or a repeated result finds this receipt and
    /// records nothing. Returns whether a workflow task was left.
    pub(crate) async fn acknowledge_cancellation_by_result(&self, task_id: &str, body: &Value) -> Result<bool> {
        let (Some(attempt_id), Some(owner)) = (body["activity_attempt_id"].as_str(), body["lease_owner"].as_str()) else {
            return Ok(false);
        };
        let mut tx = self.begin().await?;
        let Some(resumed) = self.record_result_stop(&mut tx, task_id, attempt_id, owner, body).await? else {
            return Ok(false);
        };
        tx.commit().await?;
        if resumed {
            self.wake.notify_waiters();
        }
        Ok(resumed)
    }

    /// The fenced checks and the receipt for `acknowledge_cancellation_by_result`;
    /// `None` when the result is not a stop to record.
    async fn record_result_stop(&self, tx: &mut Transaction<'_, DB>, task_id: &str, attempt_id: &str, owner: &str, body: &Value)
        -> Result<Option<bool>>
    {
        let Some(rows) = Self::attempt_rows(tx, attempt_id).await? else {
            return Ok(None);
        };
        let (Some(activity), Some(run), Some(task)) = (&rows.activity, &rows.run, &rows.task) else {
            return Ok(None);
        };
        let run_id = DB::string(run, "id")?;
        let execution_id = DB::string(activity, "id")?;
        // The original owner's cancelled attempt, still current, on the task
        // the result names.
        if DB::string(task, "id")? != task_id
            || DB::optional_string(task, "namespace")?.as_deref() != Some(self.namespace.as_ref())
            || DB::string(task, "workflow_run_id")? != run_id
            || DB::string(activity, "workflow_run_id")? != run_id
            || DB::optional_string(&rows.attempt, "workflow_task_id")?.as_deref() != Some(task_id)
            || DB::optional_string(&rows.attempt, "lease_owner")?.as_deref() != Some(owner)
            || DB::optional_string(activity, "current_attempt_id")?.as_deref() != Some(attempt_id)
            || DB::string(&rows.attempt, "status")? != "cancelled"
            || DB::string(activity, "status")? != "cancelled"
        {
            return Ok(None);
        }
        match Self::verify_activity_credential(tx, self.namespace.as_ref(), task_id, owner, body).await {
            Ok(_) => {}
            Err(RuntimeError::Refused { .. } | RuntimeError::Protocol { .. }) => return Ok(None),
            Err(error) => return Err(error),
        }
        let (run_row, facts) = Self::scope_run(tx, &run_id).await?;
        if !matches!(facts.status.as_str(), "pending" | "running" | "waiting") {
            return Ok(None);
        }
        let events = Self::scope_events(tx, &run_id).await?;
        // A remote attempt, under `wait_cancellation_completed`.
        let Some(cancelled) = events.iter().find(|event| event.kind == "ActivityCancelled"
            && event.payload["activity_execution_id"] == execution_id.as_str() && event.payload["activity_attempt_id"] == attempt_id)
        else {
            return Ok(None);
        };
        let policy = events.iter()
            .find(|event| event.kind == "ActivityScheduled" && event.payload["activity_execution_id"] == execution_id.as_str())
            .and_then(|event| event.payload["activity"]["cancellation_policy"].as_str());
        if cancelled.payload["local_activity"] == true || policy != Some("wait_cancellation_completed") {
            return Ok(None);
        }
        let Some((request_id, root_request_id, deadline)) = super::cancellation_scopes::cancellation_facts(&events, &facts, cancelled) else {
            return Ok(None);
        };
        let Some(deadline) = chrono::DateTime::parse_from_rfc3339(&deadline).ok().map(|at| at.with_timezone(&chrono::Utc)) else {
            return Ok(None);
        };
        let Some(ends) = super::cancellation_scopes::stop_deadline(&events, &facts, cancelled) else {
            return Ok(None);
        };
        let snapshot = &cancelled.payload["activity_attempt"];
        if cancelled.command_id.as_deref() != Some(request_id.as_str()) || snapshot["id"] != attempt_id || snapshot["status"] != "cancelled"
            || snapshot["lease_owner"] != owner || snapshot["task_id"] != task_id || snapshot["activity_execution_id"] != execution_id.as_str()
        {
            return Ok(None);
        }
        if Self::acknowledgement_event(tx, &run_id, &cancelled.id, attempt_id).await?.is_some() {
            return Ok(None);
        }
        let received = now();
        let at = Self::event_time(tx, &run_id, received).await?;
        let mut payload = json!({"sequence":DB::number(activity,"sequence")?,"activity_execution_id":execution_id,
            "activity_attempt_id":attempt_id,"lease_owner":owner,"cancellation_history_event_id":cancelled.id,
            "request_id":request_id,"root_request_id":root_request_id,"cleanup_deadline_at":micros(deadline),
            "callback_state":"stopped","evidence_source":"activity_result","acknowledged_at":micros(at),
            "cleanup_ends_at":micros(ends),"received_after_deadline":received >= ends});
        payload["task"] = Self::task_snapshot(task)?;
        Self::append_by_command_id(tx, &run_id, "ActivityCancellationAcknowledged", payload, Some(task_id), &request_id).await?;
        Self::query("UPDATE workflow_runs SET last_progress_at=$1 WHERE id=$2")
            .bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        let event = Self::query("SELECT h.id FROM workflow_history_events h JOIN workflow_runs r ON r.id=h.workflow_run_id AND r.last_history_sequence=h.sequence WHERE h.workflow_run_id=$1")
            .bind(&run_id).fetch_one(&mut **tx).await?;
        let event = DB::string(&event, "id")?;
        Self::stop_wait_ended(tx, attempt_id).await?;
        let resumed = Self::resume_after_stop(tx, &run_row, &facts, &request_id, &execution_id, &event).await?;
        tx.summary_changed(&run_id);
        Ok(Some(resumed))
    }

    /// `ActivityCancellationAcknowledgement::recordLocalStopped`: the hosting
    /// worker's stop receipt for a prepared local attempt an accepted request
    /// cancelled. The receipt keeps the original claim's snapshot.
    pub(super) async fn acknowledge_local_cancellation(tx: &mut Transaction<'_, DB>, attempt_id: &str, owner: &str, request_id: &str,
        task_attempt: i64) -> Result<Value>
    {
        let refused = |reason: &str| Ok(json!({"acknowledged":false,"duplicate":false,"reason":reason,"history_event_id":null}));
        if task_attempt < 1 {
            return refused("local_activity_workflow_claim_mismatch");
        }
        let Some(attempt) = Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_optional(&mut **tx).await? else {
            return refused("activity_attempt_not_found");
        };
        let Some(activity) = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(DB::string(&attempt, "activity_execution_id")?).fetch_optional(&mut **tx).await?
        else {
            return refused("activity_attempt_not_found");
        };
        if !DB::optional_document_row(&activity, "activity_options")?.is_some_and(|options| options["execution_mode"] == "local") {
            return refused("activity_is_not_local");
        }
        let run_id = DB::string(&attempt, "workflow_run_id")?;
        let task = match DB::optional_string(&attempt, "workflow_task_id")? {
            Some(task_id) => Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_optional(&mut **tx).await?,
            None => None,
        };
        let run = Self::query("SELECT id FROM workflow_runs WHERE id=$1").bind(&run_id).fetch_optional(&mut **tx).await?;
        let (Some(task), Some(_)) = (task, run) else {
            return refused("activity_claim_not_found");
        };
        let task_id = DB::string(&task, "id")?;
        let execution_id = DB::string(&activity, "id")?;
        if owner.is_empty() || request_id.is_empty()
            || DB::optional_string(&activity, "current_attempt_id")?.as_deref() != Some(attempt_id)
            || DB::string(&activity, "workflow_run_id")? != run_id
            || DB::string(&task, "workflow_run_id")? != run_id
            || DB::optional_string(&attempt, "lease_owner")?.as_deref() != Some(owner)
            || DB::string(&task, "task_type")? != "workflow"
        {
            return refused("activity_cancellation_acknowledgement_fence_mismatch");
        }
        let (_, facts) = Self::scope_run(tx, &run_id).await?;
        let events = Self::scope_events(tx, &run_id).await?;
        if facts.request_id.as_deref() != Some(request_id)
            && !events.iter().any(|event| event.kind == "CancellationScopeRequested" && event.payload["request_id"] == request_id)
        {
            return refused("cancellation_request_mismatch");
        }
        let Some((cancellation_event, cancellation)) =
            Self::activity_cancellation_event(tx, &run_id, request_id, &execution_id, attempt_id).await?
        else {
            return refused("activity_cancellation_not_recorded");
        };
        let snapshot = &cancellation["activity_attempt"];
        if snapshot["id"] != attempt_id || snapshot["status"] != "cancelled" || snapshot["lease_owner"] != owner
            || snapshot["task_id"] != task_id.as_str() || snapshot["activity_execution_id"] != execution_id.as_str()
        {
            return refused("activity_cancellation_snapshot_mismatch");
        }
        // `originalLocalClaim`: the claim that started the attempt, before
        // its cancellation.
        let Some(cancelled) = events.iter().find(|event| event.id == cancellation_event) else {
            return refused("activity_cancellation_not_recorded");
        };
        let local = |payload: &Value| payload["local_activity"] == true && payload["execution_mode"] == "local";
        let started = events.iter().find(|event| event.kind == "ActivityStarted" && event.sequence < cancelled.sequence
            && event.payload["activity_attempt_id"] == attempt_id);
        let claim = started.map(|started| started.payload["task"].clone()).unwrap_or(Value::Null);
        if !local(&cancellation) || started.is_none_or(|started| !local(&started.payload)
                || started.payload["activity_execution_id"] != cancellation["activity_execution_id"]
                || started.payload["workflow_task_id"] != task_id.as_str())
            || claim["id"] != task_id.as_str() || claim["type"] != "workflow" || claim["status"] != "leased"
            || claim["lease_owner"] != owner || claim["attempt_count"].as_i64() != Some(task_attempt)
        {
            return refused("local_activity_workflow_claim_mismatch");
        }
        let Some((root_request_id, deadline, ends)) = super::cancellation_scopes::cancellation_facts(&events, &facts, cancelled)
            .filter(|(request, _, _)| request == request_id)
            .and_then(|(_, root, deadline)| Some((root, chrono::DateTime::parse_from_rfc3339(&deadline).ok()?.with_timezone(&chrono::Utc),
                super::cancellation_scopes::stop_deadline(&events, &facts, cancelled)?)))
        else {
            return refused("cancellation_context_not_recorded");
        };
        if let Some((event, _)) = Self::acknowledgement_event(tx, &run_id, &cancellation_event, attempt_id).await? {
            return Ok(json!({"acknowledged":true,"duplicate":true,"reason":null,"history_event_id":event}));
        }
        if DB::string(&attempt, "status")? != "cancelled" || DB::string(&activity, "status")? != "cancelled" {
            return refused("activity_cancellation_not_fenced");
        }
        let received = now();
        let at = Self::event_time(tx, &run_id, received).await?;
        let payload = json!({"execution_mode":"local","local_activity":true,
            "sequence":DB::number(&activity,"sequence")?,"activity_execution_id":execution_id,
            "activity_attempt_id":attempt_id,"lease_owner":owner,"cancellation_history_event_id":cancellation_event,
            "request_id":request_id,"root_request_id":root_request_id,"cleanup_deadline_at":micros(deadline),
            "callback_state":"stopped","evidence_source":"workflow_worker","acknowledged_at":micros(at),
            "cleanup_ends_at":micros(ends),"received_after_deadline":received >= ends,"workflow_task_id":task_id,"task":claim});
        Self::append_by_command_id(tx, &run_id, "ActivityCancellationAcknowledged", payload, Some(&task_id), request_id).await?;
        Self::query("UPDATE workflow_runs SET last_progress_at=$1 WHERE id=$2")
            .bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        let event = Self::query("SELECT h.id FROM workflow_history_events h JOIN workflow_runs r ON r.id=h.workflow_run_id AND r.last_history_sequence=h.sequence WHERE h.workflow_run_id=$1")
            .bind(&run_id).fetch_one(&mut **tx).await?;
        let event = DB::string(&event, "id")?;
        Self::stop_wait_ended(tx, attempt_id).await?;
        Self::resume_activity_cancellation_wait(tx, &run_id, request_id, &execution_id, &event).await?;
        tx.summary_changed(&run_id);
        Ok(json!({"acknowledged":true,"duplicate":false,"reason":null,"history_event_id":event}))
    }

    /// The status route's `cancellation_acknowledgement` receipt: present once
    /// the run's cooperative request cancelled this attempt.
    pub(super) async fn activity_cancellation_receipt(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        execution_id: &str,
        attempt_id: &str,
    ) -> Result<Option<Value>> {
        // The execution's original fence, whichever request recorded it.
        let run_id = DB::string(run, "id")?;
        let (_, facts) = Self::scope_run(tx, &run_id).await?;
        let events = Self::scope_events(tx, &run_id).await?;
        let Some(cancelled) = events.iter().find(|event| event.kind == "ActivityCancelled" && event.payload["activity_execution_id"] == execution_id)
            .filter(|event| event.payload["activity_attempt_id"] == attempt_id)
        else {
            return Ok(None);
        };
        let Some((request_id, root_request_id, _)) = super::cancellation_scopes::cancellation_facts(&events, &facts, cancelled) else {
            return Ok(None);
        };
        // The real end, not the far date of a scope's request: a worker repeats
        // its confirmation until then (Server #2054).
        let deadline = super::cancellation_scopes::stop_deadline(&events, &facts, cancelled).map(micros);
        let cancellation_event = cancelled.id.clone();
        let mut receipt = json!({"request_id":request_id,"root_request_id":root_request_id,
            "cleanup_deadline_at":deadline,"cancellation_history_event_id":cancellation_event,
            "callback_state":"unknown","history_event_id":null,"acknowledged_at":null,"received_after_deadline":null});
        if let Some((event, payload)) = Self::acknowledgement_event(tx, &run_id, &cancellation_event, attempt_id).await? {
            receipt["callback_state"] = payload["callback_state"].clone();
            receipt["history_event_id"] = json!(event);
            receipt["acknowledged_at"] = payload["acknowledged_at"].clone();
            receipt["received_after_deadline"] = payload["received_after_deadline"].clone();
        }
        Ok(Some(receipt))
    }

    /// The `ActivityCancelled` event the request recorded for this attempt.
    async fn activity_cancellation_event(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        request_id: &str,
        execution_id: &str,
        attempt_id: &str,
    ) -> Result<Option<(String, Value)>> {
        let events = Self::query("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='ActivityCancelled' ORDER BY sequence")
            .bind(run_id).bind(request_id).fetch_all(&mut **tx).await?;
        for event in events {
            let payload = DB::document_row(&event, "payload")?;
            if payload["activity_execution_id"] == execution_id && payload["activity_attempt_id"] == attempt_id {
                return Ok(Some((DB::string(&event, "id")?, payload)));
            }
        }
        Ok(None)
    }

    /// An earlier acknowledgement of the same cancellation by this attempt.
    async fn acknowledgement_event(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        cancellation_event: &str,
        attempt_id: &str,
    ) -> Result<Option<(String, Value)>> {
        let events = Self::query("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCancellationAcknowledged' ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?;
        for event in events {
            let payload = DB::document_row(&event, "payload")?;
            if payload["cancellation_history_event_id"] == cancellation_event && payload["activity_attempt_id"] == attempt_id {
                return Ok(Some((DB::string(&event, "id")?, payload)));
            }
        }
        Ok(None)
    }
}

struct CooperativeContext {
    root_request_id: String,
    /// As the request has it.
    deadline: chrono::DateTime<chrono::Utc>,
    /// The end of the cleanup time.
    ends: chrono::DateTime<chrono::Utc>,
}

fn with_protocol(mut response: Value) -> Value {
    response["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
    response["server_capabilities"] = capabilities_slot();
    response
}
