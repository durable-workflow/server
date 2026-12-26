//! The describe fields published PHP's `WorkflowController::formatRun` adds
//! to a run: the operator actions Waterline enables, compatibility against
//! the live fleet, payload preview limits, the current wait, search
//! attributes and update diagnostics.
//!
//! Native records no command context, so describe's commands still lack
//! PHP's caller, principal and request fields, and updates carry no
//! principal or request id.
use super::{
    Result,
    backend::Backend,
    store::{Store, now},
    task_queues::json_time,
    transaction::Transaction,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

/// A run's `WorkflowStarted` payload.
pub(super) const STARTED_PAYLOAD_SQL: &str =
    "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1";

/// `oversizedPayloadPreview`: an external payload larger than the limit.
/// PHP's stored envelope names its reference `external_storage`; native's
/// names it `external_payload`.
pub(super) fn oversized(envelope: &Value) -> bool {
    ["external_storage", "external_payload"]
        .iter()
        .any(|key| envelope[key]["size_bytes"].as_i64().is_some_and(|size| size > super::payload_limits::max_payload_bytes() as i64))
}

/// Carbon's `toIso8601String()`, which PHP's run description uses.
pub(super) fn iso8601(time: Option<DateTime<Utc>>) -> Value {
    json!(time.map(|time| time.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()))
}

/// `withoutNullOrEmptyArrays`.
fn without_empty(mut value: Value) -> Value {
    if let Some(entries) = value.as_object_mut() {
        entries.retain(|_, item| !item.is_null() && item.as_array().is_none_or(|items| !items.is_empty()));
    }
    value
}

/// PHP's describe actions for a run: signal, cancel, terminate and repair
/// need the current open run; queries need a route; updates need the update
/// route's admission (`update_admissible`).
pub(super) fn actions(current: bool, terminal: bool, archived: bool, query_servable: bool, updatable: bool) -> Value {
    let open = current && !terminal;
    json!({"can_signal":open,"can_query":query_servable,"can_update":open && updatable,"can_cancel":open,
        "can_terminate":open,"can_repair":open,"can_archive":terminal && !archived})
}

/// Whether the update route would admit an update on this run now (Server
/// #1691), by the rules it applies before any one update's name or
/// arguments: the run is live and its cancellation deadline, if any, has
/// not passed (`active_run`); its update contract is captured at start or
/// bound at its first workflow task (Server #962); and that contract
/// declares at least one update. The caller checks the run is current.
pub(super) fn update_admissible(
    status: &str,
    cancellation_requested: bool,
    cancellation_deadline: Option<DateTime<Utc>>,
    started: &Value,
    bound: Option<&Value>,
) -> bool {
    let live = matches!(status, "pending" | "running" | "waiting");
    let fenced = cancellation_requested && cancellation_deadline.is_none_or(|deadline| deadline <= now());
    let contracted = super::update_contracts::captured(started) || bound.is_some();
    let contract = super::update_contracts::effective(started, bound);
    let declares = contract["declared_updates"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name.as_str().is_some_and(|name| !name.is_empty())));
    live && !fenced && contracted && declares
}

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// The registered query route for a run row, with workers whose
    /// heartbeat is newer than `stale_after` seconds.
    pub(super) async fn query_route(&self, run: &DB::Row, stale_after: i64, protected: bool) -> Result<super::query_route::QueryRoute> {
        let mut connection = self.pool.acquire().await?;
        let started = Self::started_payload(&mut connection, &DB::string(run, "id")?).await?;
        self.query_route_in(&mut connection, run, &started, stale_after, protected).await
    }

    /// The run's `WorkflowStarted` payload, or null when it has none.
    pub(super) async fn started_payload(connection: &mut DB::Connection, run_id: &str) -> Result<Value> {
        Self::query(STARTED_PAYLOAD_SQL)
            .bind(run_id)
            .fetch_optional(&mut *connection)
            .await?
            .map(|row| DB::document_row(&row, "payload"))
            .transpose()
            .map(|payload| payload.unwrap_or(Value::Null))
    }

    /// `query_route` on a given connection with the run's start payload.
    pub(super) async fn query_route_in(
        &self, connection: &mut DB::Connection, run: &DB::Row, started: &Value, stale_after: i64, protected: bool,
    ) -> Result<super::query_route::QueryRoute> {
        let task_queue = super::query_route::trimmed(DB::optional_string(run, "queue")?.as_deref()).unwrap_or("default").to_owned();
        let workflow_type = DB::optional_string(run, "workflow_type")?;
        let compatibility = DB::optional_string(run, "compatibility")?;
        let fresh_after = now() - chrono::Duration::seconds(stale_after.max(1));
        let rows = Self::query("SELECT capabilities,supported_workflow_types,build_id,last_heartbeat_at FROM workflow_worker_registrations WHERE namespace=$1 AND task_queue=$2 AND status='active' ORDER BY worker_id")
            .bind(self.namespace.as_ref())
            .bind(task_queue.as_str())
            .fetch_all(&mut *connection)
            .await?;
        let mut workers = Vec::with_capacity(rows.len());
        for row in rows {
            // `WorkerPollFence::isFresh`: a heartbeat within the stale window.
            if !DB::optional_instant(&row, "last_heartbeat_at")?.is_some_and(|heartbeat| heartbeat >= fresh_after) {
                continue;
            }
            let capabilities = DB::optional_document_row(&row, "capabilities")?.unwrap_or(Value::Null);
            if protected && !super::queries::supports_protected_queries(&capabilities) {
                continue;
            }
            workers.push(super::query_route::Worker {
                capabilities: super::query_route::strings(&capabilities),
                workflow_types: super::query_route::strings(&DB::optional_document_row(&row, "supported_workflow_types")?.unwrap_or(Value::Null)),
                build_id: super::query_route::trimmed(DB::optional_string(&row, "build_id")?.as_deref()).map(str::to_owned),
            });
        }
        let route = |workers: &[super::query_route::Worker]| super::query_route::route(
            &task_queue,
            super::query_route::trimmed(workflow_type.as_deref()),
            super::query_route::trimmed(compatibility.as_deref()),
            started,
            workers,
        );
        let routed = route(&workers);
        Ok(routed)
    }

    /// The run's search attributes, sorted by key.
    async fn typed_search_attributes(connection: &mut DB::Connection, run_id: &str) -> Result<Value> {
        let rows = Self::typed_rows(connection, run_id).await?;
        Ok(Value::Object(rows.into_iter().map(|(key, value)| (key, value.json())).collect()))
    }

    /// The rows `HistoryExport::forRun` reads for one run, as JSON.
    pub(super) async fn history_export_rows(
        &self,
        workflow_id: &str,
        run_id: &str,
        revision: Option<super::history_export::Revision>,
    ) -> Result<(super::history_export::Rows, Vec<(String, Value, Option<Value>)>)> {
        use super::history_export as export;
        // The export carries the run summary (Server #1683).
        self.run_summary_settled(run_id).await;
        let mut tx = self.begin_repeatable_read().await?;
        let run = Self::query(export::RUN_SQL)
            .bind(workflow_id)
            .bind(run_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| super::refuse(axum::http::StatusCode::NOT_FOUND, "run_not_found"))?;
        // Check enrollment in the same snapshot as the events and turn rows.
        let tracked = Self::query(DB::WORKFLOW_TURN_TRACKING_SQL)
            .bind(run_id).bind(run_id).fetch_optional(&mut *tx).await?.is_some();
        // `None` follows the run: the portable envelope frames whichever
        // revision the run has.
        let workflow_turns = match (tracked, revision) {
            (true, Some(export::Revision::WorkflowTurns) | None) => Some(Self::workflow_turn_export(&mut *tx, run_id).await?),
            (false, Some(export::Revision::Legacy) | None) => None,
            (true, Some(export::Revision::Legacy)) => return Err(super::refuse(axum::http::StatusCode::CONFLICT, "history_export_workflow_turns_required")),
            (false, Some(export::Revision::WorkflowTurns)) => return Err(super::refuse(axum::http::StatusCode::CONFLICT, "history_export_workflow_turns_unavailable")),
        };
        let mut sections = Vec::with_capacity(12);
        for (sql, columns) in [
            (export::EVENTS_SQL, export::EVENTS),
            (export::COMMANDS_SQL, export::COMMANDS),
            (export::SIGNALS_SQL, export::SIGNALS),
            (export::UPDATES_SQL, export::UPDATES),
            (export::TASKS_SQL, export::TASKS),
            (export::EXECUTIONS_SQL, export::EXECUTIONS),
            (export::ATTEMPTS_SQL, export::ATTEMPTS),
            (export::FAILURES_SQL, export::FAILURES),
            (export::PARENTS_SQL, export::LINKS),
            (export::CHILDREN_SQL, export::LINKS),
            (super::export_waits::WAITS_SQL, super::export_waits::WAITS),
            (export::SUMMARY_SQL, export::SUMMARY),
        ] {
            let rows = Self::query(sql).bind(run_id).fetch_all(&mut *tx).await?;
            sections.push(rows.iter().map(|row| export::row_json::<DB>(row, columns)).collect::<Result<Vec<_>>>()?);
        }
        let mut memo = Vec::new();
        for row in Self::query(DB::MEMO_READ).bind(run_id).fetch_all(&mut *tx).await? {
            let portable = (DB::optional_number(&row, "portable_value_sequence")? == Some(DB::number(&row, "upserted_at_sequence")?))
                .then(|| DB::optional_document_row(&row, "portable_value"))
                .transpose()?
                .flatten();
            memo.push((DB::string(&row, "key")?, DB::document_row(&row, "value")?, portable));
        }
        tx.commit().await?;
        let mut sections = sections.into_iter();
        let mut next = || sections.next().unwrap_or_default();
        let mut rows = export::Rows {
            run: export::row_json::<DB>(&run, export::RUN)?,
            events: next(),
            commands: next(),
            signals: next(),
            updates: next(),
            tasks: next(),
            executions: next(),
            attempts: next(),
            failures: next(),
            parents: next(),
            children: next(),
            waits: next(),
            workflow_turns,
            ..Default::default()
        };
        // An activity that this Server holds until the workflow has answered its
        // cancellation (Server #2199) moves with its own place in the queue.
        let held = &rows.run["cancellation_deadline_at"];
        for task in rows.tasks.iter_mut().filter(|task| !held.is_null() && task["available_at"] == *held) {
            if task["task_type"] == "activity" && task["status"] == "ready" {
                let own = if task["ready_origin_at"].is_null() { "created_at" } else { "ready_origin_at" };
                task["available_at"] = task[own].clone();
            }
        }
        if let Some(turns) = &mut rows.workflow_turns {
            turns.capture_group_wakes(&rows.tasks)?;
        }
        rows.summary = next().into_iter().next();
        rows.search_attributes = Self::typed_search_attributes(&mut *self.pool.acquire().await?, run_id).await?;
        if let Some(summary) = &rows.summary {
            rows.task_problem_badge = super::run_diagnostics::task_problem_badge(
                summary["task_problem"].as_bool().unwrap_or(false),
                summary["liveness_state"].as_str(),
                summary["wait_kind"].as_str(),
            );
        }
        Ok((rows, memo))
    }

    /// `runUpdateDiagnostics`: the run's updates in command order.
    async fn update_diagnostics(connection: &mut DB::Connection, run_id: &str) -> Result<Vec<Value>> {
        let rows = Self::query("SELECT id,workflow_command_id,workflow_instance_id,workflow_run_id,target_scope,requested_workflow_run_id,resolved_workflow_run_id,update_name,status,outcome,command_sequence,workflow_sequence,rejection_reason,validation_errors,failure_id,failure_message,accepted_at,applied_at,rejected_at,closed_at FROM workflow_updates WHERE workflow_run_id=$1 ORDER BY command_sequence,created_at,id")
            .bind(run_id)
            .fetch_all(&mut *connection)
            .await?;
        let mut updates = Vec::with_capacity(rows.len());
        for row in rows {
            let text = |field: &str| DB::optional_string(&row, field);
            updates.push(without_empty(json!({"id":text("id")?,"command_id":text("workflow_command_id")?,
                "workflow_id":text("workflow_instance_id")?,"run_id":text("workflow_run_id")?,
                "target_scope":text("target_scope")?,"requested_run_id":text("requested_workflow_run_id")?,
                "resolved_run_id":text("resolved_workflow_run_id")?,"update_name":text("update_name")?,
                "status":text("status")?,"outcome":text("outcome")?,
                "command_sequence":DB::optional_number(&row, "command_sequence")?,
                "workflow_sequence":DB::optional_number(&row, "workflow_sequence")?,
                "rejection_reason":text("rejection_reason")?,
                "validation_errors":DB::optional_document_row(&row, "validation_errors")?,
                "failure_id":text("failure_id")?,"failure_message":text("failure_message")?,
                "accepted_at":json_time(DB::optional_instant(&row, "accepted_at")?),
                "applied_at":json_time(DB::optional_instant(&row, "applied_at")?),
                "rejected_at":json_time(DB::optional_instant(&row, "rejected_at")?),
                "closed_at":json_time(DB::optional_instant(&row, "closed_at")?)})));
        }
        Ok(updates)
    }

    /// A run's compatibility marker and whether the live fleet supports it,
    /// as describe and history report them.
    pub(super) async fn compatibility_fields(&self, run: &DB::Row) -> Result<Map<String, Value>> {
        let mut connection = self.pool.acquire().await?;
        self.compatibility_fields_in(&mut connection, run).await
    }

    /// `compatibility_fields` on a given connection.
    pub(super) async fn compatibility_fields_in(&self, connection: &mut DB::Connection, run: &DB::Row) -> Result<Map<String, Value>> {
        let compatibility = DB::optional_string(run, "compatibility")?;
        let queue = DB::optional_string(run, "queue")?;
        let snapshots = self.fleet_snapshots_in(connection, now()).await?;
        let (supported, fleet_reason) = super::run_diagnostics::fleet_supports(
            &snapshots,
            compatibility.as_deref().map(str::trim).filter(|value| !value.is_empty()),
            queue.as_deref(),
        );
        Ok(Map::from_iter([
            ("compatibility".into(), json!(compatibility)),
            ("compatibility_status".into(), json!(if supported { "compatible" } else { "no_compatible_worker" })),
            ("compatibility_supported_in_fleet".into(), json!(supported)),
            ("compatibility_fleet_reason".into(), json!(fleet_reason)),
        ]))
    }

    /// The fields `formatRun` adds for a described run row.
    /// Every read goes through the caller's one read snapshot (Server #1075).
    pub(super) async fn describe_fields(
        &self,
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        current: bool,
        terminal: bool,
        input: &Value,
        output: &Value,
        stale_after: i64,
    ) -> Result<Map<String, Value>> {
        let run_id = DB::string(run, "id")?;
        // One start-payload read serves the description and the query route.
        let started = Self::started_payload(&mut **tx, &run_id).await?;
        let summary = Self::query("SELECT s.wait_kind,s.wait_reason,t.id AS retry_task_id, \
            t.available_at AS retry_available_at,t.payload AS retry_payload FROM workflow_run_summaries s \
            LEFT JOIN workflow_tasks t ON t.id=s.next_task_id AND t.workflow_run_id=s.id \
                AND t.namespace=s.namespace AND t.task_type='workflow' AND t.status IN ('ready','leased') \
            WHERE s.id=$1")
            .bind(run_id.as_str())
            .fetch_optional(&mut **tx)
            .await?;
        let (wait_kind, wait_reason) = match summary.as_ref() {
            Some(row) => (DB::optional_string(row, "wait_kind")?, DB::optional_string(row, "wait_reason")?),
            None => (None, None),
        };
        let compatibility = self.compatibility_fields_in(&mut **tx, run).await?;
        // `canServeQuery`: a run of any status with retained history is
        // queried through a registered route (Server #587; published PHP
        // refused failed, cancelled and terminated runs).
        let query_servable = current
            && !started.is_null()
            && DB::optional_instant(run, "details_pruned_at")?.is_none()
            && self.query_route_in(&mut **tx, run, &started, stale_after, false).await?.servable;
        let archived = DB::optional_instant(run, "archived_at")?.is_some();
        let (input_omitted, output_omitted) = (oversized(input), oversized(output));
        let mut fields = Map::new();
        fields.insert("business_key".into(), json!(DB::optional_string(run, "business_key")?));
        fields.insert("resume_step_sequence".into(), json!(started["resume_step_sequence"].as_i64()));
        fields.insert("recovery_kind".into(), json!(started["recovery_kind"].as_str()));
        // A redriven run continues its failed source, as its start records.
        if started["recovery_kind"] == "redrive" && started["continued_from_run_id"].is_string() {
            fields.insert("continued_from_run_id".into(), started["continued_from_run_id"].clone());
        }
        fields.extend(compatibility);
        fields.extend(super::workflow_import::provenance::<DB>(run)?);
        // `ServerWorkflowControlPlane::withDefinitionRouting`.
        // A Waterline v1 projection has no standalone routing, and may have
        // no task queue at all.
        let routing = if DB::optional_string(run, "import_source")?.as_deref() == Some(super::v1_projection::IMPORT_SOURCE) {
            Value::Null
        } else {
            self.definition_inspect(tx, run, None, Some(&started)).await?
        };
        fields.insert("definition_routing".into(), routing);
        fields.insert("payload_previews".into(), json!({"input_omitted":input_omitted,"output_omitted":output_omitted,
            "max_encoded_bytes":super::payload_limits::max_payload_bytes()}));
        fields.insert("last_progress_at".into(), iso8601(DB::optional_instant(run, "last_progress_at")?));
        fields.insert("wait_kind".into(), json!(wait_kind));
        fields.insert("wait_reason".into(), json!(wait_reason));
        if !terminal
            && let Some(summary) = &summary
            && let Some(payload) = DB::optional_document_row(summary, "retry_payload")?
            && let Some(faults) = payload[super::task_failures::CONSECUTIVE_FAULTS].as_i64().filter(|count| *count > 0)
        {
            fields.insert("workflow_task_retry".into(), json!({
                "task_id":DB::string(summary,"retry_task_id")?,
                "available_at":super::task_queues::json_time(DB::optional_instant(summary,"retry_available_at")?),
                "consecutive_fault_count":faults,
            }));
        }
        let task_attention = if terminal {
            Value::Null
        } else {
            self.task_attention_for_run(&mut **tx, &run_id).await?
        };
        fields.insert("task_attention".into(), task_attention);
        if !terminal {
            let findings = self.pending_activity_findings(tx, run, now(), stale_after).await?;
            if !findings.is_empty() {
                fields.insert("findings".into(), json!(findings));
            }
            let retrying = self.failing_activities(tx, &run_id).await?;
            if !retrying.is_empty() {
                fields.insert("retrying_activities".into(), json!(retrying));
            }
        }
        fields.insert("search_attributes".into(), Self::typed_search_attributes(&mut **tx, &run_id).await?);
        let updatable = current && !terminal && {
            let bound = if super::update_contracts::captured(&started) {
                None
            } else {
                Self::bound_contract(&mut **tx, &run_id).await?
            };
            update_admissible(
                DB::string(run, "status")?.as_str(),
                DB::optional_string(run, "cancellation_request_command_id")?.is_some(),
                DB::optional_instant(run, "cancellation_deadline_at")?,
                &started,
                bound.as_ref(),
            )
        };
        let mut actions = actions(current, terminal, archived, query_servable, updatable);
        // Core workflow#990: the redrive decision redrive itself applies.
        let blocked = self.redrive_blocked_reason(tx, run, current).await?;
        actions["can_redrive"] = json!(blocked.is_none());
        actions["redrive_blocked_reason"] = json!(blocked);
        fields.insert("actions".into(), actions);
        fields.insert("updates_scope".into(), json!("selected_run"));
        fields.insert("updates".into(), json!(Self::update_diagnostics(&mut **tx, &run_id).await?));
        // `terminalFailurePayload`: a failed run's failure, last (Server #967).
        let failure = Self::terminal_failure_describe(tx, &run_id, DB::string(run, "status")?.as_str()).await?;
        for (key, value) in failure.into_iter().flatten() {
            fields.insert(key.into(), value);
        }
        if matches!(DB::string(run, "status")?.as_str(), "cancelled" | "terminated")
            && let Some(closed) = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('WorkflowCancelled','WorkflowTerminated') ORDER BY sequence DESC LIMIT 1")
                .bind(&run_id).fetch_optional(&mut **tx).await?
        {
            let closed = DB::document_row(&closed, "payload")?;
            if let Some(reason) = closed["reason"].as_str() {
                fields.insert("stop_reason".into(), json!(reason));
            }
            if closed["cancellation_cleanup"]["failure"].is_object() {
                fields.insert("cleanup_failure".into(), closed["cancellation_cleanup"]["failure"].clone());
            }
            if closed["cancellation_cleanup"]["steps"].is_number() {
                fields.insert("cleanup_steps".into(), closed["cancellation_cleanup"]["steps"].clone());
            }
        }
        if matches!(DB::string(run, "status")?.as_str(), "completed" | "failed")
            && DB::optional_string(run, "cancellation_request_command_id")?.is_some()
            && let Some(closed) = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('WorkflowCompleted','WorkflowFailed') ORDER BY sequence DESC LIMIT 1")
                .bind(&run_id).fetch_optional(&mut **tx).await?
        {
            let closed = DB::document_row(&closed, "payload")?;
            if let Some(too_late) = closed[super::claims::TOO_LATE].as_object() {
                fields.insert(super::claims::TOO_LATE.into(), json!({"requested_at": too_late["requested_at"], "reason": too_late["reason"]}));
            }
        }
        Ok(fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_follow_php_describe() {
        assert_eq!(
            actions(true, false, false, true, false),
            json!({"can_signal":true,"can_query":true,"can_update":false,"can_cancel":true,
                "can_terminate":true,"can_repair":true,"can_archive":false})
        );
        assert_eq!(actions(true, false, false, false, true)["can_update"], true);
        // A historical run offers nothing but archive once closed.
        assert_eq!(
            actions(false, true, false, false, true),
            json!({"can_signal":false,"can_query":false,"can_update":false,"can_cancel":false,
                "can_terminate":false,"can_repair":false,"can_archive":true})
        );
        assert_eq!(actions(true, true, true, false, false)["can_archive"], false);
    }

    #[test]
    fn updates_are_offered_only_where_the_update_route_admits_them() {
        let declared = json!({"declared_updates":["set"]});
        let none = json!({"declared_updates":[]});
        let uncaptured = json!({});
        let later = now() + chrono::Duration::seconds(60);
        let earlier = now() - chrono::Duration::seconds(1);
        for status in ["pending", "running", "waiting"] {
            assert!(update_admissible(status, false, None, &declared, None), "{status}");
        }
        for status in ["completed", "failed", "cancelled", "terminated", "continued"] {
            assert!(!update_admissible(status, false, None, &declared, None), "{status}");
        }
        // A cancellation request fences updates once its deadline passes.
        assert!(update_admissible("running", true, Some(later), &declared, None));
        assert!(!update_admissible("running", true, Some(earlier), &declared, None));
        assert!(!update_admissible("running", true, None, &declared, None));
        // No contract yet, or one that declares no update.
        assert!(!update_admissible("running", false, None, &uncaptured, None));
        assert!(!update_admissible("running", false, None, &none, None));
        assert!(update_admissible("running", false, None, &uncaptured, Some(&declared)));
        assert!(!update_admissible("running", false, None, &uncaptured, Some(&none)));
        // A start-captured contract is never widened by a bound one.
        assert!(!update_admissible("running", false, None, &none, Some(&declared)));
    }

    #[test]
    fn previews_and_filters_follow_php() {
        assert!(oversized(&json!({"external_storage":{"size_bytes":2 * 1024 * 1024 + 1}})));
        assert!(!oversized(&json!({"external_storage":{"size_bytes":2 * 1024 * 1024}})));
        assert!(!oversized(&json!({"codec":"avro","blob":"AA=="})));
        assert!(oversized(&json!({"codec":"avro","external_payload":{"size_bytes":2 * 1024 * 1024 + 1}})));
        assert!(!oversized(&json!({"codec":"avro","external_payload":{"size_bytes":2 * 1024 * 1024}})));
        assert_eq!(without_empty(json!({"a":null,"b":[],"c":{},"d":0})), json!({"c":{},"d":0}));
        let time = DateTime::parse_from_rfc3339("2026-10-21T07:38:51.123Z").unwrap().with_timezone(&Utc);
        assert_eq!(iso8601(Some(time)), json!("2026-10-21T07:38:51+00:00"));
    }
}
