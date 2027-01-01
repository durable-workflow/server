//! Failed-run redrive follows Core's `DefaultWorkflowControlPlane::redrive`
//! and `FailedRunRedriveEligibility` (Workflow 2.33.0; the plan itself is
//! `redrive_plan`): a failed run continues in a new run whose history reuses
//! the steps recorded before the failed step. The workflow resumes at that
//! step.
use super::validation::{self, Rule};
use super::redrive_plan::{self, Event, Plan, SourceRun};
use super::workflow_turn_import::{Application, Projection, StagedMarker, Turn};
use super::workflow_turns::PortableOpenTurn;
use super::{Result, RuntimeError, backend::Backend, refuse, store::{Store, id, now}, transaction::Transaction};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeMap, BTreeSet};

/// `WorkflowController::redriveRun`'s rules.
const RULES: &validation::Rules = &[("request_id", &[Rule::Nullable, Rule::String, Rule::Max(191)])];

pub(super) fn request_id(body: &Value) -> Result<Option<String>> {
    let body = validation::request_fields(body.clone());
    validation::validate(&body, RULES)?;
    Ok(body["request_id"].as_str().map(str::to_owned))
}

/// Carbon's `toIso8601String`: whole seconds with an explicit offset.
fn iso(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

/// Replay clocks retain the persisted instant's precision. Deadline formatting
/// remains separate; rounding a clock changes workflow decisions on replay.
fn replay_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)
}

/// What an accepted redrive continues from.
struct Decision {
    resume: i64,
    reused: Vec<redrive_plan::Reused>,
    started: Value,
    tracked: Option<TrackedRedrive>,
}

struct TrackedRedrive {
    events: Vec<Event>,
    turns: Vec<Turn>,
    inputs: Vec<Application>,
    staged_patch_states: BTreeMap<String, String>,
}

/// `Serializer::unserializeWithCodec` for the codec native writes. Another
/// codec's payload is not decoded here; the SDK that wrote it replays it.
fn decodes(codec: &str, blob: &str) -> bool {
    if codec != "avro" {
        return true;
    }
    crate::codec::ValueCodec::new().is_ok_and(|codec| codec.decode(blob).is_ok())
}

/// Replaces each id that is a whole string value.
fn renamed(value: &mut Value, ids: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(new) = ids.get(text.as_str()) {
                new.clone_into(text);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| renamed(item, ids)),
        Value::Object(fields) => fields.values_mut().for_each(|item| renamed(item, ids)),
        _ => {}
    }
}

/// PHP's answer for a redrive that was not accepted.
fn rejected(workflow_id: &str, source: &str, reason: &str, status: StatusCode) -> (StatusCode, Value) {
    (status, json!({"workflow_run_id":null,"continued_from_run_id":source,"resume_step_sequence":null,"task_id":null,
        "reason":reason,"run_id":source,"command_status":"rejected","outcome":"rejected","accepted":false,"workflow_id":workflow_id}))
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
    /// `FailedRunRedriveEligibility::evaluate`: whether redrive accepts this
    /// source run, and if not, why. Redrive applies it inside its transaction
    /// (`presented`: compare the worker cohort's definition); describe reads
    /// the same decision.
    async fn redrive_decision(&self, tx: &mut Transaction<'_, DB>, source: &DB::Row, current: bool, presented: bool)
        -> Result<std::result::Result<Decision, &'static str>> {
        if !current {
            return Ok(Err("source_run_not_current"));
        }
        let source_id = DB::string(source, "id")?;
        let source_id = source_id.as_str();
        let mut events = Vec::new();
        for row in Self::query("SELECT sequence,event_type,payload,recorded_at,workflow_task_id,workflow_command_id FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence")
            .bind(source_id).fetch_all(&mut **tx).await?
        {
            events.push(Event { sequence: DB::number(&row, "sequence")?, kind: DB::string(&row, "event_type")?,
                payload: DB::document_row(&row, "payload")?, recorded_at: DB::instant(&row, "recorded_at")?,
                task_id: DB::optional_string(&row, "workflow_task_id")?, command_id: DB::optional_string(&row, "workflow_command_id")? });
        }
        let withdrawn = super::withdrawn_events::withdrawn(events.iter().map(|event| (event.kind.as_str(), &event.payload)));
        events.retain(|event| !withdrawn.contains(&event.sequence));
        let instance_id = DB::string(source, "workflow_instance_id")?;
        // A redrive successor's reused messages may name an earlier run of
        // the instance (`FailedRunRedrivePlan::provenance`).
        let mut earlier_runs = std::collections::BTreeSet::new();
        let successor = events.iter().find(|event| event.kind == "WorkflowStarted").is_some_and(|event| event.payload["recovery_kind"] == "redrive");
        if successor {
            for row in Self::query("SELECT id FROM workflow_runs WHERE workflow_instance_id=$1 AND run_number<$2")
                .bind(instance_id.as_str()).bind(DB::number(source, "run_number")?).fetch_all(&mut **tx).await?
            {
                earlier_runs.insert(DB::string(&row, "id")?);
            }
        }
        let (status, workflow_class, workflow_type) = (DB::string(source, "status")?, DB::string(source, "workflow_class")?, DB::string(source, "workflow_type")?);
        let payload_codec = DB::optional_string(source, "payload_codec")?;
        let run = SourceRun { id: source_id, instance_id: &instance_id, workflow_class: &workflow_class, workflow_type: &workflow_type,
            status: &status, payload_codec: payload_codec.as_deref(), earlier_runs: &earlier_runs };
        let Plan { resume, resume_history_sequence, failed_step_kind, reused, service_unqualified, references } = match redrive_plan::plan(&run, &events, &decodes) {
            Ok(plan) => plan,
            Err(reason) => return Ok(Err(reason)),
        };
        // Start-time and inherited memos and search attributes carry to the
        // successor as they are (server#980). A value workflow code upserted
        // must come from an upsert step the plan reuses
        // (`FailedRunRedriveEligibility::rowsMatchReusedUpserts`).
        for (sql, kind) in [
            ("SELECT upserted_at_sequence FROM workflow_memos WHERE workflow_run_id=$1 AND upserted_at_sequence>0 AND inherited_from_parent=false", "MemoUpserted"),
            ("SELECT upserted_at_sequence FROM workflow_search_attributes WHERE workflow_run_id=$1 AND upserted_at_sequence>0 AND inherited_from_parent=false", "SearchAttributesUpserted"),
        ] {
            for row in Self::query(sql).bind(source_id).fetch_all(&mut **tx).await? {
                let sequence = DB::number(&row, "upserted_at_sequence")?;
                if !reused.iter().any(|step| step.kind == kind && step.payload["sequence"].as_i64() == Some(sequence)) {
                    return Ok(Err("unsupported_visibility_metadata"));
                }
            }
        }
        let child = Self::scalar("SELECT COUNT(*) FROM workflow_links WHERE child_workflow_run_id=$1 AND link_type='child_workflow'")
            .bind(source_id).fetch_one(&mut **tx).await?;
        if child > 0 {
            return Ok(Err("unsupported_source_link_or_payload"));
        }
        // The successor names the same stored objects, and retention keeps an
        // object while any run names it. One that is already gone would leave
        // the successor unable to replay.
        let arguments = DB::optional_string(source, "arguments")?;
        if let Some(blob) = arguments.as_deref().filter(|blob| blob.starts_with(super::external_resolution::STORED_PREFIX)) {
            let Some(input) = super::retention_payloads::native_reference(blob) else {
                return Ok(Err("unsupported_source_link_or_payload"));
            };
            if !self.payload_registered(tx, &input.reference_id).await? {
                return Ok(Err("unsupported_source_link_or_payload"));
            }
        }
        for reference in &references {
            if !self.payload_registered(tx, reference).await? {
                return Ok(Err("unavailable_activity_result"));
            }
        }
        let at = now();
        let execution_deadline = DB::optional_instant(source, "execution_deadline_at")?;
        if execution_deadline.is_some_and(|deadline| at >= deadline) {
            return Ok(Err("execution_deadline_elapsed"));
        }
        let mut started = events.iter().find(|event| event.kind == "WorkflowStarted").map(|event| event.payload.clone()).unwrap_or(Value::Null);
        if let Some(fields) = started.as_object_mut() {
            fields.remove("command");
            fields.remove("task");
        }
        let filled = |value: &Value| !(value.is_null() || value == &json!([]) || value == &json!({}) || value == "" || value == &json!(false));
        if filled(&started["parent_workflow_run_id"]) {
            return Ok(Err("unsupported_source_metadata"));
        }
        // An applied update ran a handler at a point between steps that the
        // plan doesn't keep, so a run with one is refused before anything is
        // written.
        if started["workflow_definition_fingerprint_source"] == "worker" && service_unqualified {
            return Ok(Err("service_redrive_history_not_qualified"));
        }
        // An external workflow's definition must still match its worker cohort.
        let queue = DB::string(source, "queue")?;
        let recorded = started["workflow_definition_fingerprint"].as_str().filter(|value| !value.is_empty());
        if workflow_class != workflow_type || recorded.is_none() {
            return Ok(Err("workflow_definition_unavailable_or_changed"));
        }
        // Redrive compares the cohort's fingerprint (`ServerWorkflowControlPlane::
        // redrive`: the source run's own cohort, its build or the unversioned
        // workers). Describe cannot know which worker will take the run, so it
        // needs only a recorded one.
        let restricted = redrive_plan::RESTRICTED.iter().find(|(holds, _)| reused.iter().any(holds)).map(|(_, reason)| *reason);
        if presented || restricted.is_some() {
            let workers = Self::start_workers(tx, &self.namespace, &queue, self.worker_stale_after_seconds).await?;
            let source_cohort = super::start_definition::Cohort::of_run(DB::optional_string(source, "compatibility")?.as_deref());
            if let Some(reason) = restricted.filter(|_| !super::start_definition::replays_copied_records(&workers, &workflow_type, &source_cohort)) {
                return Ok(Err(reason));
            }
            let cohort = super::start_definition::fingerprint_for(&workers, &workflow_type, &source_cohort);
            if presented && recorded != cohort.as_deref() {
                return Ok(Err("workflow_definition_unavailable_or_changed"));
            }
        }
        // The same code would throw at the same step again. Native has no
        // local class to change the definition to (Core's
        // `allow_definition_change` applies only to an embedded class).
        if failed_step_kind == "workflow_code" {
            return Ok(Err("workflow_code_failure_requires_corrected_definition"));
        }
        // Only an embedded workflow class replays these steps in Core, and
        // native runs every workflow on a service worker.
        if service_unqualified {
            return Ok(Err("service_redrive_history_not_qualified"));
        }
        let tracked = match Self::tracked_redrive(tx, source_id, events, &reused, resume_history_sequence).await? {
            Ok(tracked) => tracked,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(Ok(Decision { resume, reused, started, tracked }))
    }

    async fn payload_registered(&self, tx: &mut Transaction<'_, DB>, reference_id: &str) -> Result<bool> {
        Ok(Self::scalar("SELECT COUNT(*) FROM runtime_external_payloads WHERE id=$1 AND namespace=$2")
            .bind(reference_id).bind(self.namespace.as_ref()).fetch_one(&mut **tx).await? > 0)
    }

    /// Retain the command and outcome history that a turn-aware worker
    /// replays. The failed step is authored again in its original turn.
    async fn tracked_redrive(
        tx: &mut Transaction<'_, DB>,
        source_id: &str,
        events: Vec<Event>,
        reused: &[redrive_plan::Reused],
        resume_history_sequence: Option<i64>,
    ) -> Result<std::result::Result<Option<TrackedRedrive>, &'static str>> {
        const UNSUPPORTED: &str = "redrive_turn_projection_not_qualified";
        let projection = Self::workflow_turn_projection_through(tx, source_id, DB::HISTORY_SEQUENCE_MAX).await?;
        if projection.turns.is_empty() {
            return Ok(if reused.iter().any(|step| step.payload["staged_workflow_patch"] == true) {
                Err(UNSUPPORTED)
            } else {
                Ok(None)
            });
        }
        // The turn copy keeps the original interleaving. Only steps that one
        // event settles are qualified for it.
        if reused.iter().any(|step| !step.lifecycle.is_empty() || matches!(step.kind.as_str(), "MemoUpserted" | "SearchAttributesUpserted")) {
            return Ok(Err("service_redrive_history_not_qualified"));
        }
        let Some(resume) = resume_history_sequence else {
            return Ok(Err(UNSUPPORTED));
        };
        let Some(resume_turn) = projection.turns.iter().find(|turn| {
            turn.history_start_sequence < resume && turn.history_end_sequence.is_none_or(|end| resume <= end)
        }) else {
            return Ok(Err(UNSUPPORTED));
        };
        let events: Vec<Event> = events.into_iter().take_while(|event| event.sequence < resume)
            .filter(|event| !matches!(event.kind.as_str(), "StartAccepted" | "WorkflowStarted" | "MessageCursorAdvanced"))
            .collect();
        // The successor has two new start events. Remap every retained cut
        // and reference against the same ordered set of copied source events.
        let cut = |sequence| 2 + events.partition_point(|event| event.sequence <= sequence) as i64;
        let mapped = |sequence| events.binary_search_by_key(&sequence, |event| event.sequence)
            .ok().map(|index| 3 + index as i64);
        if reused.iter().any(|step| mapped(step.history_sequence).is_none()) {
            return Ok(Err(UNSUPPORTED));
        }
        let mut inputs = Vec::new();
        for source in &projection.inputs {
            if let Some(history_sequence) = mapped(source.history_sequence) {
                if source.turn_sequence > resume_turn.turn_sequence {
                    return Ok(Err(UNSUPPORTED));
                }
                inputs.push(Application { history_sequence, turn_sequence: source.turn_sequence });
            }
        }
        let applied: BTreeSet<_> = inputs.iter().map(|input| input.history_sequence).collect();
        if reused.iter().any(|step| matches!(step.kind.as_str(), "ActivityCompleted" | "TimerFired")
            && !mapped(step.history_sequence).is_some_and(|sequence| applied.contains(&sequence)))
        {
            return Ok(Err(UNSUPPORTED));
        }
        let turns = projection.turns.iter().take_while(|turn| turn.turn_sequence <= resume_turn.turn_sequence)
            .map(|turn| Turn {
                turn_sequence: turn.turn_sequence,
                history_start_sequence: cut(turn.history_start_sequence),
                history_end_sequence: turn.history_end_sequence.filter(|_| turn.turn_sequence < resume_turn.turn_sequence).map(cut),
            }).collect();
        let row = Self::query("SELECT staged_patch_states FROM dw_workflow_turns WHERE workflow_run_id=$1 AND turn_sequence=$2")
            .bind(source_id).bind(resume_turn.turn_sequence).fetch_one(&mut **tx).await?;
        let staged_patch_states = DB::optional_document_row(&row, "staged_patch_states")?
            .map(serde_json::from_value).transpose()?.unwrap_or_default();
        Ok(Ok(Some(TrackedRedrive { events, turns, inputs, staged_patch_states })))
    }

    /// `FailedRunRedriveEligibility::blockedReason` for describe: the reason
    /// redrive would refuse this run, or `None` when it would accept it.
    pub(super) async fn redrive_blocked_reason(&self, tx: &mut Transaction<'_, DB>, run: &DB::Row, current: bool)
        -> Result<Option<&'static str>> {
        if DB::string(run, "status")? != "failed" {
            return Ok(Some("run_not_failed"));
        }
        let redriven = Self::scalar("SELECT COUNT(*) FROM workflow_links WHERE parent_workflow_run_id=$1 AND link_type='redrive'")
            .bind(DB::string(run, "id")?).fetch_one(&mut **tx).await?;
        if redriven > 0 {
            return Ok(Some("already_redriven"));
        }
        Ok(self.redrive_decision(tx, run, current, false).await?.err())
    }

    pub(crate) async fn redrive_run(
        &self,
        workflow_id: &str,
        source_id: &str,
        request_id: Option<String>,
        context: Value,
    ) -> Result<(StatusCode, Value)> {
        let mut tx = self.begin().await?;
        let instance = Self::query("SELECT current_run_id FROM workflow_instances WHERE id=$1 AND namespace=$2")
            .bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "run_not_found"))?;
        let source = Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2")
            .bind(source_id).bind(workflow_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "run_not_found"))?;
        // A source already redriven answers with its continuation.
        if let Some(link) = Self::query("SELECT child_workflow_run_id,sequence FROM workflow_links WHERE parent_workflow_run_id=$1 AND link_type='redrive'")
            .bind(source_id).fetch_optional(&mut *tx).await?
        {
            let continued = DB::string(&link, "child_workflow_run_id")?;
            return Ok((StatusCode::OK, json!({"workflow_run_id":continued,"continued_from_run_id":source_id,
                "resume_step_sequence":DB::optional_number(&link, "sequence")?,"task_id":null,"reason":null,
                "run_id":continued,"command_status":"accepted","outcome":"redriven","workflow_id":workflow_id})));
        }
        let conflict = |reason: &str| Ok(rejected(workflow_id, source_id, reason, StatusCode::CONFLICT));
        let current = DB::optional_string(&instance, "current_run_id")?.as_deref() == Some(source_id);
        let Decision { resume, reused, started, tracked } = match self.redrive_decision(&mut tx, &source, current, true).await? {
            Ok(decision) => decision,
            Err(reason) => return conflict(reason),
        };
        let at = now();
        let execution_deadline = DB::optional_instant(&source, "execution_deadline_at")?;
        let run_timeout = DB::optional_number(&source, "run_timeout_seconds")?.filter(|seconds| *seconds > 0);
        let run_deadline = run_timeout.map(|seconds| at + chrono::Duration::seconds(seconds));
        let mut started = started;
        let workflow_type = DB::string(&source, "workflow_type")?;
        let queue = DB::string(&source, "queue")?;
        if let Some(request_id) = &request_id {
            let used = Self::scalar("SELECT COUNT(*) FROM workflow_commands WHERE workflow_instance_id=$1 AND command_type='redrive' AND request_id=$2")
                .bind(workflow_id).bind(request_id.as_str()).fetch_one(&mut *tx).await?;
            if used > 0 {
                return conflict("request_id_already_used");
            }
        }
        let run_id = id();
        let run_number = DB::number(&source, "run_number")? + 1;
        Self::query("INSERT INTO workflow_runs(id,workflow_instance_id,workflow_type,workflow_class,run_number,status,payload_codec,arguments,queue,run_timeout_seconds,execution_deadline_at,run_deadline_at,started_at,created_at,updated_at,namespace,last_progress_at,business_key,visibility_labels,compatibility,connection,priority,fairness_key,fairness_weight,last_command_sequence) SELECT $1,workflow_instance_id,workflow_type,workflow_class,$2,'pending',payload_codec,arguments,queue,run_timeout_seconds,execution_deadline_at,$3,$4,$5,$6,namespace,$7,business_key,visibility_labels,compatibility,connection,priority,fairness_key,fairness_weight,1 FROM workflow_runs WHERE id=$8")
            .bind(&run_id).bind(run_number).bind(DB::optional_time(run_deadline)).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(source_id).execute(&mut *tx).await?;
        for sql in [DB::MEMO_REDRIVE_COPY, DB::SEARCH_ATTRIBUTE_REDRIVE_COPY] {
            Self::query(sql).bind(&run_id).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(source_id).execute(&mut *tx).await?;
        }
        let command_id = id();
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,requested_workflow_run_id,resolved_workflow_run_id,command_type,target_scope,source,status,outcome,workflow_type,payload_codec,command_sequence,accepted_at,applied_at,context,request_id) VALUES ($1,$2,$3,$4,$5,'redrive','run','control_plane','accepted','redriven',$6,'avro',1,$7,$8,$9,$10)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(source_id).bind(&run_id).bind(&workflow_type)
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::document(&context)).bind(request_id.as_deref())
            .execute(&mut *tx).await?;
        let link_id = id();
        Self::query("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id,is_primary_parent,created_at,updated_at) VALUES ($1,'redrive',$2,$3,$4,$5,$6,TRUE,$7,$8)")
            .bind(&link_id).bind(resume).bind(workflow_id).bind(source_id).bind(workflow_id).bind(&run_id)
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut *tx).await?;
        Self::query("UPDATE workflow_instances SET current_run_id=$1,run_count=$2,updated_at=$3 WHERE id=$4")
            .bind(&run_id).bind(run_number).bind(DB::bind_time(at)).bind(workflow_id).execute(&mut *tx).await?;
        Self::append(&mut tx, &run_id, "StartAccepted", json!({"workflow_command_id":command_id,"workflow_instance_id":workflow_id,
            "workflow_run_id":run_id,"workflow_class":workflow_type,"workflow_type":workflow_type,"outcome":"redriven"}), None, Some(&command_id)).await?;
        let source_started = DB::optional_instant(&source, "started_at")?;
        let replayed = started["replayed_started_at"].as_str().map(str::to_owned).or_else(|| source_started.map(replay_time));
        if !started.is_object() {
            started = json!({});
        }
        for (key, value) in [("workflow_instance_id", json!(workflow_id)), ("workflow_run_id", json!(run_id)),
            ("workflow_command_id", json!(command_id)), ("continued_from_run_id", json!(source_id)),
            ("resume_step_sequence", json!(resume)), ("recovery_kind", json!("redrive")),
            ("execution_deadline_at", json!(execution_deadline.map(iso))), ("run_deadline_at", json!(run_deadline.map(iso))),
            ("replayed_started_at", json!(replayed)), ("workflow_link_id", json!(link_id))] {
            started[key] = value;
        }
        // Server #1201: the successor keeps the source's allowance, with its
        // work deadlines derived from its own clocks.
        if let Some(allowance) = super::timeout_cleanup::allowance(&started) {
            started[super::timeout_cleanup::STARTED_KEY] = super::timeout_cleanup::started_payload(allowance, execution_deadline, run_deadline);
        }
        Self::append(&mut tx, &run_id, "WorkflowStarted", started, None, Some(&command_id)).await?;
        let task_id = if let Some(tracked) = tracked {
            Self::write_tracked_redrive(&mut tx, source_id, &run_id, &queue, tracked).await?
        } else {
            Self::write_legacy_redrive(&mut tx, source_id, &run_id, &queue, reused).await?
        };
        tx.summary_changed(source_id);
        tx.summary_changed(&run_id);
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok((StatusCode::ACCEPTED, json!({"workflow_run_id":run_id,"continued_from_run_id":source_id,"resume_step_sequence":resume,
            "task_id":task_id,"reason":null,"run_id":run_id,"command_status":"accepted","outcome":"redriven","workflow_id":workflow_id})))
    }

    async fn write_legacy_redrive(
        tx: &mut Transaction<'_, DB>, source_id: &str, run_id: &str, queue: &str, mut reused: Vec<redrive_plan::Reused>,
    ) -> Result<String> {
        // Core's redrive writer copies each reused step in step
        // order. A step reused more than once keeps the time it first ran.
        // The run has consumed the messages that its copied steps took.
        let mut position = 0;
        for event in reused.iter().flat_map(|step| &step.lifecycle).filter(|event| event.kind == "SignalApplied") {
            if let Some(command) = Self::query("SELECT message_sequence FROM workflow_commands WHERE id=$1")
                .bind(event.payload["workflow_command_id"].as_str()).fetch_optional(&mut **tx).await?
            {
                position = position.max(DB::optional_number(&command, "message_sequence")?.unwrap_or(0));
            }
        }
        if position > 0 {
            Self::query("UPDATE workflow_runs SET message_cursor_position=$1 WHERE id=$2")
                .bind(position).bind(run_id).execute(&mut **tx).await?;
        }
        let last = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
        let last = DB::number(&last, "last_history_sequence")?;
        place_messages(&mut reused, last + 1);
        for step in reused {
            if !step.lifecycle.is_empty() {
                Self::write_whole_step(tx, source_id, run_id, step.lifecycle).await?;
                continue;
            }
            let payload = &step.payload;
            let recorded_at = payload["reused_recorded_at"].as_str().map(str::to_owned).unwrap_or_else(|| replay_time(step.recorded_at));
            if let Some(mut scheduled) = step.scheduled_payload {
                // This timer already fired. Reuse its two events with one new
                // identity, without inserting a timer row or runnable task.
                let timer_id = id();
                scheduled["timer_id"] = json!(timer_id);
                Self::append(tx, run_id, "TimerScheduled", scheduled, None, None).await?;
                let mut fired = step.payload;
                fired["timer_id"] = json!(timer_id);
                fired["reused_from_run_id"] = json!(source_id);
                fired["reused_recorded_at"] = json!(recorded_at);
                Self::append(tx, run_id, "TimerFired", fired, None, None).await?;
                continue;
            }
            if step.kind != "ActivityCompleted" {
                let mut marker = step.payload.clone();
                marker["reused_from_run_id"] = json!(source_id);
                marker["reused_recorded_at"] = json!(recorded_at);
                Self::append(tx, run_id, &step.kind, marker, None, None).await?;
                continue;
            }
            let mut completed = json!({"activity_execution_id":id(),
                "activity_class":payload["activity_class"],"activity_type":payload["activity_type"],"sequence":payload["sequence"],
                "result":payload["result"],"payload_codec":payload["payload_codec"].as_str().unwrap_or("avro"),
                "reused_from_run_id":source_id,"reused_activity_execution_id":payload["activity_execution_id"],
                "reused_recorded_at":recorded_at});
            // A group member replays only with the group it was authored in.
            for field in super::completion_rules::PARALLEL_FIELDS {
                if let Some(value) = payload.get(*field).filter(|value| !value.is_null()) {
                    completed[*field] = value.clone();
                }
            }
            Self::append(tx, run_id, "ActivityCompleted", completed, None, None).await?;
        }
        Self::create_task(tx, run_id, queue, "workflow", json!({})).await
    }

    /// Every event of a step, in order. An activity gets a new execution and
    /// attempts, as a reused completion does, because the ids are unique
    /// across runs. Its children and signals keep theirs: they are the same
    /// child runs and signals.
    async fn write_whole_step(tx: &mut Transaction<'_, DB>, source_id: &str, run_id: &str, events: Vec<Event>) -> Result<()> {
        let mut ids: BTreeMap<String, String> = BTreeMap::new();
        for event in &events {
            for field in ["activity_execution_id", "activity_attempt_id"] {
                if let Some(known) = event.payload[field].as_str().filter(|known| !known.is_empty() && !ids.contains_key(*known)) {
                    let known = known.to_owned();
                    ids.insert(known, id());
                }
            }
        }
        for event in events {
            let mut payload = event.payload;
            let execution = payload["activity_execution_id"].as_str().map(str::to_owned);
            renamed(&mut payload, &ids);
            if let Some(execution) = execution {
                payload["reused_activity_execution_id"] = json!(execution);
            }
            payload["reused_from_run_id"] = json!(source_id);
            if payload["reused_recorded_at"].is_null() {
                payload["reused_recorded_at"] = json!(replay_time(event.recorded_at));
            }
            Self::append(tx, run_id, &event.kind, payload, None, None).await?;
        }
        Ok(())
    }

    async fn write_tracked_redrive(
        tx: &mut Transaction<'_, DB>, source_id: &str, run_id: &str, queue: &str, tracked: TrackedRedrive,
    ) -> Result<String> {
        let mut markers = Vec::new();
        let mut timer_ids = BTreeMap::new();
        for event in tracked.events {
            let mut payload = event.payload;
            // History export rebuilds timers from these events. Each run
            // needs its own identity so both histories can be imported.
            if matches!(event.kind.as_str(), "TimerScheduled" | "TimerFired") {
                let previous = super::text(&payload, "timer_id")?.to_owned();
                let timer = timer_ids.entry(previous).or_insert_with(id);
                payload["timer_id"] = json!(timer);
            }
            let fields = payload.as_object_mut().ok_or_else(|| refuse(StatusCode::CONFLICT, "redrive_turn_projection_not_qualified"))?;
            fields.remove("task");
            fields.remove("command");
            fields.insert("reused_from_run_id".into(), json!(source_id));
            fields.entry("reused_recorded_at").or_insert_with(|| json!(replay_time(event.recorded_at)));
            let staged = if event.kind == "VersionMarkerRecorded" && payload["staged_workflow_patch"] == true {
                let change_id = super::text(&payload, "change_id")?.to_owned();
                let version = payload["version"].as_i64().filter(|version| matches!(version, -1 | 1))
                    .ok_or_else(|| refuse(StatusCode::CONFLICT, "redrive_turn_projection_not_qualified"))?;
                Some((change_id, version))
            } else {
                None
            };
            let event_id = Self::append_returning(tx, run_id, &event.kind, payload, None, None).await?;
            if let Some((change_id, version)) = staged {
                markers.push(StagedMarker { event_id, change_id, version });
            }
        }
        let task_id = Self::create_task(tx, run_id, queue, "workflow", json!({})).await?;
        let resume = tracked.turns.last().expect("tracked redrive has a resume turn");
        let open = PortableOpenTurn { turn_sequence: resume.turn_sequence, workflow_task_id: task_id.clone(),
            staged_patch_states: tracked.staged_patch_states };
        Self::restore_workflow_turns(tx, run_id, &Projection {
            turns: tracked.turns, inputs: tracked.inputs, open: Some(open), markers, group_wakes: BTreeMap::new(),
            // The append loop already projected any retained authoring marker.
            first_group_authoring: None,
        }).await?;
        Ok(task_id)
    }
}

/// `seen_through` of a copied message names an event of the copies, too. The
/// first one gets the sequence `first`.
fn place_messages(reused: &mut [redrive_plan::Reused], first: i64) {
    let mut places: Vec<(i64, i64)> = (1..first).map(|sequence| (sequence, sequence)).collect();
    for step in reused.iter() {
        let mut copied: Vec<i64> = step.lifecycle.iter().map(|event| event.sequence).collect();
        if copied.is_empty() {
            copied = vec![step.history_sequence; 1 + usize::from(step.scheduled_payload.is_some())];
        }
        places.extend(copied.into_iter().zip(places.len() as i64 + 1..));
    }
    for event in reused.iter_mut().flat_map(|step| &mut step.lifecycle) {
        if let Some(seen) = event.payload.get_mut(super::claims::SEEN_THROUGH) {
            let through = seen.as_i64().unwrap_or(0);
            *seen = json!(places.iter().filter(|(before, _)| *before <= through).map(|(_, now)| *now).max().unwrap_or(0));
        }
    }
}

/// A rejected or unknown redrive for a run outside this namespace.
pub(super) fn run_not_found(workflow_id: &str, run_id: &str) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::NOT_FOUND,
        response: json!({"message":"Workflow run not found.","reason":"run_not_found","workflow_id":workflow_id,"run_id":run_id}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The source recorded a start, a failed step that isn't copied, a timer and
    // a signal wait. The signal came when the workflow knew the timer's end.
    #[test]
    fn a_copied_message_names_the_copy_of_the_event_it_named() {
        let step = |kind: &str, sequence, scheduled_payload, lifecycle| redrive_plan::Reused { kind: kind.into(), payload: json!({}),
            recorded_at: chrono::Utc::now(), history_sequence: sequence, scheduled_payload, lifecycle };
        let event = |sequence, payload| redrive_plan::Event { sequence, kind: "SignalApplied".into(), payload,
            recorded_at: chrono::Utc::now(), task_id: None, command_id: None };
        for (seen, expected) in [(0, 0), (2, 2), (5, 2), (8, 4), (9, 5), (12, 5)] {
            let mut reused = [step("TimerFired", 8, Some(json!({})), vec![]),
                step("SignalApplied", 9, None, vec![event(9, json!({})), event(13, json!({"seen_through": seen}))])];
            place_messages(&mut reused, 3);
            assert_eq!(reused[1].lifecycle[1].payload["seen_through"], expected, "{seen}");
        }
    }
}
