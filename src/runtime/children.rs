//! Sequential child outcomes and abandoned-parent cleanup retain the original call.
//! A retried child keeps the call under a new link (`child_retries`).
//! Flat child-only all groups keep their path on every physical child link.
use super::schedule_storage::iso8601;
use super::transaction::Transaction;
use super::{
    Result,
    backend::Backend,
    envelope, external_resolution::PreparedExternal, refuse,
    store::{Store, id, now},
    text, wire,
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

/// `start_child_workflow.await` (Server #966): the default waits for the
/// child's result; `started` also gives the parent a turn when the start
/// commits.
pub(super) const AWAIT_RESULT: &str = "result";
pub(super) const AWAIT_STARTED: &str = "started";
pub(super) const CAPABILITY_EXPLICIT_ID: &str = "child_workflow_explicit_id";

/// A started child: its first workflow task, and the start turn payload a
/// parent gets when it asked for one.
pub(super) struct StartedChild {
    pub(super) task: String,
    pub(super) turn: Value,
}

#[derive(Clone, Copy)]
pub(super) enum ChildResolution<'a> {
    Completed(&'a str),
    Cancelled(&'a Value),
    Terminated(&'a Value),
    Failed(&'a Value),
}

pub(super) enum ChildParentResume {
    New,
    Existing { id: String, status: String },
}

fn requested_id(command: &Value) -> Result<Option<&str>> {
    let Some(value) = command.get("workflow_id") else {
        return Ok(None);
    };
    let identifier = value.as_str().filter(|identifier| {
        identifier.len() <= super::start_request::WORKFLOW_ID_MAX_LENGTH
            && super::start_request::workflow_id_pattern(identifier)
    });
    identifier.map(Some).ok_or_else(|| {
        super::validation::failure(vec![(
            "commands.workflow_id".to_owned(),
            vec!["The child workflow_id must be a non-empty URL-safe string of at most 128 characters.".to_owned()],
        )])
        .expect("one message")
    })
}

pub(super) fn validate_child(command: &Value, protected_arguments: bool) -> Result<()> {
    super::selections::fields(
        command,
        &[
            "type",
            "workflow_type",
            "workflow_id",
            "arguments",
            "payload_codec",
            "queue",
            "parent_close_policy",
            "cancellation_policy",
            "retry_policy",
            "execution_timeout_seconds",
            "run_timeout_seconds",
            "timeout_cleanup_seconds",
            "await",
        ],
    )?;
    requested_id(command)?;
    if command.get("payload_codec").is_some_and(|codec| codec != "avro") {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_child_payload_codec"));
    }
    let parallel = super::selections::metadata(command, "child")?;
    // This slice qualifies result barriers. A committed-start handle inside
    // a barrier has a different wakeup contract and stays separately refused.
    if parallel.get("parallel_group_id").is_some() && command["await"] == AWAIT_STARTED {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "development_parallel_group_unqualified",
        ));
    }
    if text(command, "workflow_type")?.len() > 191
        || command.get("queue").is_some_and(|queue| {
            queue
                .as_str()
                .is_none_or(|queue| queue.trim().is_empty() || queue.len() > 191)
        })
    {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_child_options",
        ));
    }
    policies(command)?;
    if !protected_arguments {
        envelope(command, "arguments")?;
    }
    // A deadline or backoff too far away for a timestamp is refused, as a
    // timer delay or an activity backoff is.
    let now = now();
    for field in ["execution_timeout_seconds", "run_timeout_seconds"] {
        if let Some(seconds) = super::child_retries::timeout(command, field)
            && super::child_retries::after(now, seconds).is_none()
        {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_child_timeout",
            ));
        }
    }
    let backoff = command["retry_policy"]["backoff_seconds"].as_array();
    if backoff.into_iter().flatten().filter_map(Value::as_i64)
        .any(|seconds| super::child_retries::after(now, seconds).is_none())
    {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_child_retry_policy",
        ));
    }
    Ok(())
}

const PARENT_CLOSE_POLICIES: [&str; 3] = ["abandon", "request_cancellation", "terminate"];
const CANCELLATION_POLICIES: [&str; 3] = ["try_cancel", "wait_cancellation_completed", "abandon"];

/// A child's parent-close and cancellation policies.
pub(super) struct ChildPolicies {
    pub(super) parent_close: String,
    pub(super) cancellation: String,
}

impl ChildPolicies {
    /// `WorkerController::childCancellationPolicyGuard`: these policies need
    /// a cooperative claim on protocol 1.20.
    pub(super) fn cooperative(&self) -> bool {
        self.parent_close == "request_cancellation" || self.cancellation != "abandon"
    }
}

/// Published PHP's rules for the two policies. Laravel trims the request and
/// turns blank strings into null, so a blank policy is the default `abandon`.
/// The request rules (`nullable|string`, and `in:` for the cancellation
/// policy) refuse first; the command normalizer then checks the parent-close
/// value.
pub(super) fn policies(command: &Value) -> Result<ChildPolicies> {
    let mut errors = Vec::new();
    let mut read = |field: &str| match command.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
        Some(_) => {
            errors.push((
                format!("commands.0.{field}"),
                vec![format!("The commands.0.{field} field must be a string.")],
            ));
            None
        }
    };
    let parent_close = read("parent_close_policy");
    let cancellation = read("cancellation_policy");
    if cancellation
        .as_deref()
        .is_some_and(|value| !CANCELLATION_POLICIES.contains(&value))
    {
        errors.push((
            "commands.0.cancellation_policy".into(),
            vec!["The selected commands.0.cancellation_policy is invalid.".into()],
        ));
    }
    if let Some(error) = super::validation::failure(errors) {
        return Err(error);
    }
    if parent_close.as_deref().is_some_and(|value| !PARENT_CLOSE_POLICIES.contains(&value)) {
        let message = "The parent_close_policy must be one of: abandon, request_cancellation, terminate.";
        return Err(super::validation::invalid("commands.0.parent_close_policy", message));
    }
    Ok(ChildPolicies {
        parent_close: parent_close.unwrap_or_else(|| "abandon".into()),
        cancellation: cancellation.unwrap_or_else(|| "abandon".into()),
    })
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
    /// Also a service call's caller (Server #1746).
    pub(super) async fn child_parent_resume(
        tx: &mut Transaction<'_, DB>,
        parent: &DB::Row,
        group_wake: Option<&super::workflow_turns::GroupWakeInput>,
    ) -> Result<ChildParentResume> {
        let run_id = DB::string(parent, "id")?;
        let tasks = Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased') ORDER BY id LIMIT 1001")
            .bind(&run_id).fetch_all(&mut **tx).await?;
        if tasks.is_empty() {
            return Ok(ChildParentResume::New);
        }
        let cancelling = Self::cancellation_request(parent)?.is_some();
        if cancelling && tasks.len() > 1000 {
            return Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "cancellation_inventory_exceeds_budget",
            ));
        }

        let frozen_writer = if let Some(wake) = group_wake {
            let row = Self::query("SELECT writing_task_id FROM dw_workflow_turns WHERE workflow_run_id=$1 AND open_guard=1 AND history_start_sequence<$2")
                .bind(&run_id).bind(wake.history_sequence).fetch_optional(&mut **tx).await?;
            row.as_ref().map(|row| DB::optional_string(row, "writing_task_id")).transpose()?.flatten()
        } else {
            None
        };
        for task in &tasks {
            let status = DB::string(task, "status")?;
            // A ready task replays the parent. A leased one may already be
            // reading older history, also in a cleanup (Server #2195).
            if status != "ready"
                || DB::document_row(task, "payload")?["workflow_update_id"].is_string()
            {
                continue;
            }
            let id = DB::string(task, "id")?;
            // A replacement that owns an open turn reads the same frozen cut.
            // A later group outcome needs a task eligible for the next turn.
            if group_wake.is_some() && frozen_writer.as_deref() == Some(id.as_str()) {
                continue;
            }
            return Ok(ChildParentResume::Existing { id, status });
        }
        // An update's task may wait for a worker that has the update's handler
        // (Server #2063), so the parent gets its own beside it.
        Ok(ChildParentResume::New)
    }

    /// A child link whose call row agrees with it, and its recorded parent-close
    /// and cancellation policies (PHP reads a missing cancellation policy as
    /// `abandon`), or `None`.
    pub(super) async fn child_link_policies(
        tx: &mut Transaction<'_, DB>,
        link: &DB::Row,
    ) -> Result<Option<(String, String)>> {
        let calls = Self::query("SELECT * FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2 LIMIT 2")
            .bind(DB::string(link,"parent_workflow_run_id")?).bind(DB::number(link,"sequence")?)
            .fetch_all(&mut **tx).await?;
        match calls.as_slice() {
            [call] => Self::child_call_policies(link, call),
            _ => Ok(None),
        }
    }

    /// `child_link_policies` for a link and the one call at its sequence.
    pub(super) fn child_call_policies(link: &DB::Row, call: &DB::Row) -> Result<Option<(String, String)>> {
        if DB::string(link, "link_type")? != "child_workflow" {
            return Ok(None);
        }
        let Some(parent_close) = DB::optional_string(link, "parent_close_policy")? else {
            return Ok(None);
        };
        let metadata = DB::document_row(call, "metadata")?;
        let cancellation = metadata["cancellation_policy"].as_str().unwrap_or("abandon").to_owned();
        let moved = Self::child_call_moved(&metadata);
        let consistent = DB::string(call, "parent_workflow_instance_id")?
            == DB::string(link, "parent_workflow_instance_id")?
            && DB::optional_string(call, "resolved_child_instance_id")?
                == Some(DB::string(link, "child_workflow_instance_id")?)
            && (moved
                || DB::optional_string(call, "resolved_child_run_id")?
                    == Some(DB::string(link, "child_workflow_run_id")?))
            && DB::optional_string(call, "parent_close_policy")?.as_deref() == Some(parent_close.as_str())
            && (moved || metadata["child_call_id"] == DB::string(link, "id")?)
            && matches!(
                DB::string(call, "status")?.as_str(),
                "started" | "completed" | "failed" | "cancelled" | "terminated"
            );
        Ok(consistent.then_some((parent_close, cancellation)))
    }

    /// Whether a child call has more than its first run. A retry
    /// (`markChildCallRetryStarted`) and a child that continues as new
    /// (`markChildCallContinued`) each add a link of their own; the first link
    /// keeps the call's id, and the call names the latest run.
    pub(super) fn child_call_moved(metadata: &Value) -> bool {
        metadata["attempt_count"].as_i64().is_some_and(|attempts| attempts > 1)
            || metadata["continuation_count"].as_i64().is_some_and(|continued| continued > 0)
    }

    /// `externalCommandContract`: the type's contract from the most recently
    /// heartbeated active worker, in the start's cohort when it has one.
    pub(super) async fn attach_workflow_contract(
        tx: &mut Transaction<'_, DB>,
        queue: &str,
        workflow_type: &str,
        cohort: Option<&super::start_definition::Cohort>,
        started: &mut Value,
    ) -> Result<()> {
        let instance = Self::query("SELECT namespace FROM workflow_instances WHERE id=$1")
            .bind(text(started, "workflow_instance_id")?)
            .fetch_one(&mut **tx)
            .await?;
        let namespace = DB::string(&instance, "namespace")?;
        let workers = Self::query("SELECT build_id,supported_workflow_types,workflow_command_contracts FROM workflow_worker_registrations WHERE task_queue=$1 AND status='active' AND workflow_command_contracts IS NOT NULL AND last_heartbeat_at>$2 AND namespace=$3 ORDER BY last_heartbeat_at DESC,id DESC LIMIT 100")
            .bind(queue).bind(DB::bind_time(now() - chrono::Duration::seconds(60))).bind(&namespace).fetch_all(&mut **tx).await?;
        for worker in workers {
            let build = DB::optional_string(&worker, "build_id")?;
            if cohort.is_some_and(|cohort| !cohort.admits(build.as_deref())) {
                continue;
            }
            if DB::document_row(&worker, "supported_workflow_types")?
                .as_array()
                .is_some_and(|types| types.iter().any(|value| value == workflow_type))
            {
                let contracts = DB::document_row(&worker, "workflow_command_contracts")?;
                if let Some(fields) = super::update_contracts::started_fields(workflow_type, contracts.get(workflow_type)) {
                    for (key, value) in fields {
                        started[key] = value;
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_child(
        tx: &mut Transaction<'_, DB>,
        parent: &DB::Row,
        task: &DB::Row,
        command: &Value,
        sequence: i64,
        stale_after: i64,
        prepared: Option<&PreparedExternal>,
    ) -> Result<StartedChild> {
        let task_id = &DB::string(task, "id")?;
        let parent_run = DB::string(parent, "id")?;
        let parent_instance = DB::string(parent, "workflow_instance_id")?;
        let parallel = super::selections::metadata(command, "child")?;
        super::selections::check_sequence(&parallel, sequence)?;
        // Published PHP starts a child whatever else the parent has open:
        // activities, timers, waits and other children. A replayed completion
        // is handled by the enclosing immutable task receipt.
        let workflow_type = text(command, "workflow_type")?;
        let queue = command
            .get("queue")
            .map_or(Ok(DB::string(parent, "queue")?), |_| {
                text(command, "queue").map(str::to_owned)
            })?;
        let policies = policies(command)?;
        let requested = requested_id(command)?;
        let child_instance = requested.map_or_else(id, str::to_owned);
        let child_run = id();
        let call = id();
        // A child lives in its parent's namespace (ChildWorkflowNamespaceProjection).
        let namespace = DB::optional_string(parent, "namespace")?;
        let started_at = now();
        // `ChildCallService`: a child keeps its parent's build pin. A child of
        // an unpinned parent is unpinned too (checked against published 2.11.1).
        let compatibility = DB::optional_string(parent, "compatibility")?.filter(|build| !build.trim().is_empty());
        // `applyStartChildWorkflow`: each deadline follows its own timeout.
        // A child without timeout options has no budget or deadline, whatever
        // its parent's, unless its namespace sets a maximum (server#1473). The
        // child captures those limits at its first start. ChildWorkflowScheduled
        // keeps the authored options for replay, and ChildRunStarted records the
        // effective policy that retries reuse.
        use super::workflow_deadline_limits::{Limits, attach_receipt};
        let requested_timeouts = Limits {
            execution: super::child_retries::timeout(command, "execution_timeout_seconds"),
            run: super::child_retries::timeout(command, "run_timeout_seconds"),
        };
        let (timeouts, deadline_receipt) = Self::workflow_deadline_limits(tx, namespace.as_deref().unwrap_or("default"))
            .await?.apply(requested_timeouts);
        let Limits { execution: execution_timeout, run: run_timeout } = timeouts;
        let authored_timeout_policy = super::child_retries::timeout_snapshot(requested_timeouts.execution, requested_timeouts.run);
        let execution_deadline = super::start_request::persisted_deadline::<DB>(started_at, execution_timeout, "execution_timeout_seconds")?;
        let run_deadline = super::start_request::persisted_deadline::<DB>(started_at, run_timeout, "run_timeout_seconds")?;
        let retry_policy = super::child_retries::retry_snapshot(command);
        let timeout_policy = super::child_retries::timeout_snapshot(execution_timeout, run_timeout);
        // Server #1201: a child has its own opt-in, admitted like a start's
        // on the child's queue; the parent's never carries over.
        let timeout_cleanup = command.get("timeout_cleanup_seconds").and_then(Value::as_i64);
        if let Some(allowance) = timeout_cleanup {
            if let Some(_message) = super::timeout_cleanup::admission_error(allowance, execution_timeout, run_timeout) {
                return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_child_timeout_cleanup"));
            }
            Self::assert_timeout_cleanup_worker(tx, namespace.as_deref().unwrap_or("default"), &queue, stale_after).await?;
        }
        let arguments = if let Some(prepared) = prepared {
            Self::claim_external_for(tx, namespace.as_deref().unwrap_or("default"), &prepared.reference, &prepared.uri).await?;
            prepared.stored()
        } else {
            envelope(command, "arguments")?
        };
        let inserted = Self::query("INSERT INTO workflow_instances(id,namespace,workflow_type,workflow_class,current_run_id,run_count,started_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,1,$6,$7,$8)")
            .bind(&child_instance).bind(namespace.as_deref()).bind(workflow_type).bind(workflow_type).bind(&child_run).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).execute(&mut **tx).await;
        match inserted {
            Ok(_) => {}
            Err(sqlx::Error::Database(error)) if requested.is_some() && error.is_unique_violation() => {
                return Err(refuse(StatusCode::CONFLICT, "child_workflow_id_unavailable"));
            }
            Err(error) => return Err(error.into()),
        }
        Self::query("INSERT INTO workflow_runs(id,workflow_instance_id,namespace,workflow_type,workflow_class,run_number,status,payload_codec,arguments,queue,started_at,created_at,updated_at,last_progress_at,compatibility,run_timeout_seconds,execution_deadline_at,run_deadline_at) VALUES ($1,$2,$3,$4,$5,1,'pending','avro',$6,$7,$8,$9,$10,$11,$12,NULLIF($13,0),$14,$15)")
            .bind(&child_run).bind(&child_instance).bind(namespace.as_deref()).bind(workflow_type).bind(workflow_type).bind(&arguments).bind(&queue).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(compatibility.as_deref())
            // Timeouts are at least one second; zero binds "no timeout".
            .bind(run_timeout.unwrap_or(0)).bind(DB::optional_time(execution_deadline)).bind(DB::optional_time(run_deadline)).execute(&mut **tx).await?;
        // `inheritTypedVisibilityMetadata`: the child takes its parent's memos
        // and search attributes.
        let memos = Self::inheritable_memos(tx, &parent_run).await?;
        Self::inherit_visibility(
            tx,
            memos,
            &parent_run,
            &child_run,
            &child_instance,
            started_at,
        )
        .await?;
        Self::query("INSERT INTO workflow_child_calls(parent_workflow_run_id,parent_workflow_instance_id,sequence,child_workflow_type,child_workflow_class,resolved_child_instance_id,resolved_child_run_id,parent_close_policy,cancellation_propagation,queue,status,scheduled_at,started_at,arguments,metadata,created_at,updated_at,retry_policy,timeout_policy,requested_child_id) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,($9<>'abandon'),$10,'started',$11,$12,$13,$14,$15,$16,$17,$18,$19)")
            .bind(&parent_run).bind(&parent_instance).bind(sequence).bind(workflow_type).bind(workflow_type).bind(&child_instance).bind(&child_run).bind(&policies.parent_close).bind(&policies.cancellation).bind(&queue).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at))
            .bind(DB::document(&json!({"payload":arguments}))).bind(DB::document(&json!({"child_call_id":call,"attempt_count":1,"cancellation_policy":policies.cancellation}))).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at))
            .bind(retry_policy.as_ref().map(DB::document)).bind(timeout_policy.as_ref().map(DB::document)).bind(requested).execute(&mut **tx).await?;
        Self::query("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id,is_primary_parent,parent_close_policy,created_at,updated_at,parallel_group_path) VALUES ($1,'child_workflow',$2,$3,$4,$5,$6,TRUE,$7,$8,$9,$10)")
            .bind(&call).bind(sequence).bind(&parent_instance).bind(&parent_run).bind(&child_instance).bind(&child_run).bind(&policies.parent_close).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at))
            .bind(parallel.get("parallel_group_path").map(DB::document)).execute(&mut **tx).await?;
        let mut scheduled = json!({"sequence":sequence,"workflow_link_id":call,"child_call_id":call,"child_workflow_instance_id":child_instance,"child_workflow_run_id":child_run,"child_workflow_class":workflow_type,"child_workflow_type":workflow_type,"parent_close_policy":policies.parent_close,"cancellation_policy":policies.cancellation,"retry_policy":retry_policy,"timeout_policy":authored_timeout_policy});
        super::selections::merge(&mut scheduled, &parallel);
        // Server #1800: a scoped child names its scope on both events, as
        // the engine's `ScopedChildCancellation::members` reads them.
        if let Some(scope) = command.get("cancellation_scope_id").filter(|scope| scope.is_string()) {
            scheduled["cancellation_scope_id"] = scope.clone();
        }
        let mut started = scheduled.clone();
        if let Some(identifier) = requested {
            scheduled["requested_child_id"] = json!(identifier);
        }
        Self::mark_group_input_authoring(tx, &parent_run, &DB::document_row(task, "payload")?, &mut scheduled, "child").await?;
        Self::append(
            tx,
            &parent_run,
            "ChildWorkflowScheduled",
            scheduled,
            Some(task_id),
            None,
        )
        .await?;
        let deadlines = json!({"execution_timeout_seconds":execution_timeout,"run_timeout_seconds":run_timeout,
            "execution_deadline_at":execution_deadline.map(iso8601),"run_deadline_at":run_deadline.map(iso8601)});
        started["child_run_number"] = json!(1);
        started["timeout_policy"] = json!(timeout_policy);
        attach_receipt(&mut started, deadline_receipt.as_ref());
        for (field, value) in deadlines.as_object().expect("an object") {
            started[field] = value.clone();
        }
        Self::append(
            tx,
            &parent_run,
            "ChildRunStarted",
            started,
            Some(task_id),
            None,
        )
        .await?;
        let mut child_started = json!({"workflow_class":workflow_type,"workflow_type":workflow_type,"workflow_instance_id":child_instance,"workflow_run_id":child_run,"parent_workflow_instance_id":parent_instance,"parent_workflow_run_id":parent_run,"parent_sequence":sequence,"workflow_link_id":call,"child_call_id":call,"retry_policy":retry_policy,"timeout_policy":timeout_policy});
        for (field, value) in deadlines.as_object().expect("an object") {
            child_started[field] = value.clone();
        }
        attach_receipt(&mut child_started, deadline_receipt.as_ref());
        if let Some(allowance) = timeout_cleanup {
            child_started[super::timeout_cleanup::STARTED_KEY] =
                super::timeout_cleanup::started_payload(allowance, execution_deadline, run_deadline);
        }
        Self::attach_workflow_contract(tx, &queue, workflow_type, None, &mut child_started).await?;
        Self::append(tx, &child_run, "WorkflowStarted", child_started, None, None).await?;
        let child_task = Self::create_initial_workflow_task(tx, &child_run, &queue).await?;
        Self::mark_run_waiting(tx, &parent_run).await?;
        // What a start turn names: this call, frozen at its first run.
        let turn = json!({"workflow_wait_kind":"child_started","child_call_id":call,"child_workflow_run_id":child_run,
            "resume_source_kind":"child_workflow_run","resume_source_id":child_run,"workflow_sequence":sequence,
            "workflow_event_type":"ChildRunStarted"});
        Ok(StartedChild {
            task: child_task,
            turn,
        })
    }

    /// The parent's start turn (Server #966): one fresh workflow task, created
    /// with the completion that committed an `await: "started"` child start,
    /// unless that completion closed the parent. As for a child's resolution
    /// (`child_parent_resume`), only a ready workflow task that replays the
    /// parent can carry the committed `ChildWorkflowScheduled` and
    /// `ChildRunStarted` history instead: an update task does not replay the
    /// workflow, and a leased task may have read history before the start.
    pub(super) async fn child_start_turn(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task_id: &str,
        queue: &str,
        turn: Value,
    ) -> Result<Option<String>> {
        let open = Self::scalar("SELECT COUNT(*) FROM workflow_runs WHERE id=$1 AND status IN ('pending','running','waiting')")
            .bind(run_id)
            .fetch_one(&mut **tx)
            .await?;
        if open == 0 {
            return Ok(None);
        }
        let ready = Self::query("SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready' AND id<>$2 ORDER BY id LIMIT 1001")
            .bind(run_id)
            .bind(task_id)
            .fetch_all(&mut **tx)
            .await?;
        for task in &ready {
            if DB::document_row(task, "payload")?["workflow_update_id"].as_str().is_none() {
                return Ok(None);
            }
        }
        Self::create_task(tx, run_id, queue, "workflow", turn).await.map(Some)
    }

    pub(super) async fn complete_child(
        tx: &mut Transaction<'_, DB>,
        child: &DB::Row,
        output: &str,
        closed_at: DateTime<Utc>,
    ) -> Result<()> {
        Self::resolve_child(tx, child, ChildResolution::Completed(output), closed_at).await
    }

    /// Whether the run's or a scope's cancellation asked this child to stop
    /// and is held until it has.
    async fn cancellation_awaits_child(tx: &mut Transaction<'_, DB>, parent_run: &str, sequence: i64) -> Result<bool> {
        for request in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ChildCancellationRequested'")
            .bind(parent_run).fetch_all(&mut **tx).await?
        {
            let request = DB::document_row(&request, "payload")?;
            if request["sequence"] == sequence && request["policy"] == "wait_cancellation_completed" {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) async fn resolve_child(
        tx: &mut Transaction<'_, DB>,
        child: &DB::Row,
        resolution: ChildResolution<'_>,
        closed_at: DateTime<Utc>,
    ) -> Result<()> {
        // Every closing run passes here: the service calls it is the started
        // target of, or hosts the activity of, close with it (Server #1746).
        let child_run = DB::string(child, "id")?;
        Box::pin(Self::close_linked_service_calls(tx, &child_run, resolution, closed_at)).await?;
        let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
            .bind(&child_run).fetch_one(&mut **tx).await?;
        let original = DB::document_row(&started, "payload")?;
        let links = Self::query("SELECT * FROM workflow_links WHERE child_workflow_run_id=$1 AND link_type='child_workflow' LIMIT 2").bind(&child_run).fetch_all(&mut **tx).await?;
        if links.is_empty() && original["parent_workflow_run_id"].is_null() {
            return Ok(());
        }
        if links.is_empty() {
            // Retention removed the closed parent's details and its links with
            // them. The child closes on its own.
            let retained = Self::scalar("SELECT COUNT(*) FROM workflow_runs WHERE id=$1 AND details_pruned_at IS NULL")
                .bind(original["parent_workflow_run_id"].as_str()).fetch_one(&mut **tx).await?;
            return if retained == 0 { Ok(()) } else { Err(refuse(StatusCode::CONFLICT, "child_call_mismatch")) };
        }
        if links.len() != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "unsupported_child_parent_links",
            ));
        }
        let link = &links[0];
        let parallel = super::selections::child_metadata(DB::optional_document_row(
            link,
            "parallel_group_path",
        )?)?;
        let parent_run = DB::string(link, "parent_workflow_run_id")?;
        let sequence = DB::number(link, "sequence")?;
        let link_id = DB::string(link, "id")?;
        // `createParentResumeTasks` resolves only an open parent run, before
        // reading the call: a closed or replaced parent takes no resolution,
        // and its call stays as the parent left it. An abandoned child, or a
        // child that continued as new after its parent closed (its call still
        // names the first run, `markChildCallContinued`), closes then.
        let Some(parent) = Self::query("SELECT r.*,i.current_run_id FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id=$1")
            .bind(&parent_run).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
        if !matches!(
            DB::string(&parent, "status")?.as_str(),
            "pending" | "running" | "waiting"
        ) || DB::string(&parent, "current_run_id")? != parent_run
        {
            // A child its parent handed over at continue-as-new (workflow#868)
            // is retried under the policy the parent recorded while a run of
            // the chain still supervises it (workflow#1107). The closed
            // parent's history stays final.
            if matches!(resolution, ChildResolution::Failed(_))
                && !matches!(DB::string(&parent, "status")?.as_str(), "pending" | "running" | "waiting")
            {
                Self::retry_handed_over_child(tx, &parent, link, child, sequence, &original).await?;
            }
            return Ok(());
        }
        if DB::string(&parent, "workflow_instance_id")?
            != DB::string(link, "parent_workflow_instance_id")?
        {
            return Err(refuse(StatusCode::CONFLICT, "child_call_mismatch"));
        }
        // A child that continued as new keeps its first call: its started
        // event names the continue-as-new link and the original call, and the
        // parent's link to it is a new one (`applyContinueAsNew`).
        let continued = original["continued_from_run_id"].is_string();
        // A retried child keeps its first call too; its own link is new
        // (`startChildRetryIfAvailable`).
        let retried = original["retry_of_child_workflow_run_id"].is_string();
        let call_id = if continued || retried {
            original["child_call_id"].as_str().map(str::to_owned).ok_or_else(|| refuse(StatusCode::CONFLICT, "child_call_mismatch"))?
        } else {
            link_id.clone()
        };
        if original["parent_workflow_run_id"] != parent_run
            || original["parent_workflow_instance_id"]
                != DB::string(link, "parent_workflow_instance_id")?
            || original["parent_sequence"] != sequence
            || (!continued && original["workflow_link_id"] != link_id)
            || original["child_call_id"] != call_id
            || original["workflow_instance_id"] != DB::string(child, "workflow_instance_id")?
            || original["workflow_run_id"] != child_run
        {
            return Err(refuse(StatusCode::CONFLICT, "child_call_mismatch"));
        }
        let calls = Self::query("SELECT * FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2 LIMIT 2").bind(&parent_run).bind(sequence).fetch_all(&mut **tx).await?;
        let call = calls
            .first()
            .filter(|_| calls.len() == 1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "child_call_mismatch"))?;
        if DB::string(call, "status")? != "started"
            || DB::optional_string(call, "resolved_child_run_id")?.as_deref() != Some(&child_run)
            || DB::optional_string(call, "resolved_child_instance_id")?.as_deref()
                != Some(&DB::string(child, "workflow_instance_id")?)
            || DB::document_row(call, "metadata")?["child_call_id"] != call_id
            // A continued child may run a new workflow type; the call keeps
            // the type it started with, as PHP's does.
            || (!continued && DB::string(call, "child_workflow_type")? != DB::string(child, "workflow_type")?)
            || DB::string(link, "child_workflow_instance_id")?
                != DB::string(child, "workflow_instance_id")?
            || DB::string(call, "parent_workflow_instance_id")?
                != DB::string(link, "parent_workflow_instance_id")?
        {
            return Err(refuse(StatusCode::CONFLICT, "child_call_mismatch"));
        }
        // `dispatchParentResumeTasksForRun`: a failed child is retried, when
        // its policy allows, before the parent sees it fail.
        if matches!(resolution, ChildResolution::Failed(_))
            && Self::start_child_retry(tx, &parent, link, call, child, sequence, &call_id, false).await?
        {
            return Ok(());
        }
        let (status, event_type) = match resolution {
            ChildResolution::Completed(_) => ("completed", "ChildRunCompleted"),
            ChildResolution::Cancelled(_) => ("cancelled", "ChildRunCancelled"),
            ChildResolution::Terminated(_) => ("terminated", "ChildRunTerminated"),
            ChildResolution::Failed(_) => ("failed", "ChildRunFailed"),
        };
        Self::query("UPDATE workflow_child_calls SET status=$1,closed_reason=$2,closed_at=$3,updated_at=$4 WHERE id=$5")
            .bind(status).bind(status).bind(DB::bind_time(closed_at)).bind(DB::bind_time(closed_at)).bind(DB::number(call, "id")?).execute(&mut **tx).await?;
        if let ChildResolution::Failed(failure) = resolution {
            Self::query("UPDATE workflow_child_calls SET failure_reference=$1 WHERE id=$2")
                .bind(text(failure, "failure_id")?)
                .bind(DB::number(call, "id")?)
                .execute(&mut **tx)
                .await?;
        }
        // The event names the child run's closed reason: a run that timed
        // out failed with `timed_out`, and one whose cleanup failed was
        // cancelled with `cleanup_failed`. The call keeps its status.
        let closed_reason = match resolution {
            ChildResolution::Failed(failure) if failure["timeout_kind"].is_string() => "timed_out",
            ChildResolution::Cancelled(cancelled) => cancelled["closed_reason"].as_str().unwrap_or(status),
            _ => status,
        };
        let mut payload = json!({"sequence":sequence,"workflow_link_id":link_id,"child_call_id":call_id,"child_workflow_instance_id":DB::string(child,"workflow_instance_id")?,"child_workflow_run_id":child_run,"child_workflow_class":DB::string(child,"workflow_class")?,"child_workflow_type":DB::string(child,"workflow_type")?,"child_run_number":DB::number(child,"run_number")?,"child_status":status,"closed_reason":closed_reason,"closed_at":closed_at});
        match resolution {
            ChildResolution::Completed(output) => {
                payload["output"] = wire(output);
                payload["result"] = wire(output);
                payload["payload_codec"] = json!("avro");
            }
            ChildResolution::Cancelled(failure)
            | ChildResolution::Terminated(failure)
            | ChildResolution::Failed(failure) => {
                for field in [
                    "failure_id",
                    "failure_category",
                    "message",
                ] {
                    payload[field] = failure[field].clone();
                }
                for field in ["exception_type", "exception_class"] {
                    if !failure[field].is_null() {
                        payload[field] = failure[field].clone();
                    }
                }
                if matches!(resolution, ChildResolution::Failed(_)) {
                    if failure["non_retryable"] == true {
                        payload["non_retryable"] = json!(true);
                    }
                    if !failure["exception"].is_null() {
                        payload["exception"] = failure["exception"].clone();
                    }
                }
            }
        }
        super::selections::merge(&mut payload, &parallel);
        let event_id = Self::append_returning(tx, &parent_run, event_type, payload, None, None).await?;
        // A cancellation that waits for this child goes on now. Its group or
        // race has ended with it, and gets no outcome of its own.
        let cancelled = parallel.get("parallel_group_id").is_some() && Self::cancellation_awaits_child(tx, &parent_run, sequence).await?;
        if !cancelled && Self::cancel_remaining_siblings(
            tx, &parent_run, &parallel, matches!(resolution, ChildResolution::Completed(_)),
        ).await? {
            return Ok(());
        }
        // Record the outcome even while the all barrier remains closed. The
        // last successful member observes every committed call under the same
        // parent transition lock; any failed member wakes the parent at once,
        // except in a `settle` group, which waits for every outcome.
        if !cancelled && (matches!(resolution, ChildResolution::Completed(_)) || super::all_groups::settles(&parallel))
            && !Self::all_groups_closed(tx, &parent_run, &parallel).await?
        {
            return Ok(());
        }
        if !cancelled && super::selections::is_selection(&parallel) {
            let first_child_run = if link_id == call_id {
                child_run.clone()
            } else {
                let first = Self::query(
                    "SELECT child_workflow_run_id FROM workflow_links WHERE id=$1 AND parent_workflow_run_id=$2 AND link_type='child_workflow'",
                )
                .bind(&call_id).bind(&parent_run).fetch_one(&mut **tx).await?;
                DB::string(&first, "child_workflow_run_id")?
            };
            Self::resolve_selection(tx, &parent_run, &parallel, "child", &first_child_run, event_type).await?;
        }
        let group_wake = if event_type == "ChildRunCancelled"
            && super::all_groups::records_member_wake(&parallel, "child")
            && Self::group_wakes_enabled(tx, &parent_run).await?
        {
            Self::grouped_child_cancellation_wake(tx, &parent_run, &event_id, &parallel).await?
        } else {
            None
        };
        let parent_resume = Self::child_parent_resume(tx, &parent, group_wake.as_ref()).await?;
        let (task_id, task_status) = match parent_resume {
            ChildParentResume::Existing { id, status } => (id, status),
            ChildParentResume::New => {
                let mut resume = json!({"workflow_wait_kind":"child","child_call_id":call_id,"child_workflow_run_id":child_run,
                    "resume_source_kind":"child_workflow_run","resume_source_id":child_run,"workflow_sequence":sequence,
                    "workflow_event_type":event_type,"open_wait_id":format!("child:{call_id}")});
                if tx.workflow_turn_enrollment.records_child_inputs()
                    && parallel.get("parallel_group_id").is_none()
                    && DB::string(&parent, "status")? == "waiting"
                {
                    let last_end = Self::scalar("SELECT COALESCE(history_end_sequence,-1) FROM dw_workflow_turns WHERE workflow_run_id=$1 ORDER BY turn_sequence DESC LIMIT 1")
                        .bind(&parent_run).fetch_optional(&mut **tx).await?;
                    if last_end.is_some_and(|end| end >= 0) {
                        resume[super::workflow_turns::CHILD_RESUME_EVENT] = json!(event_id);
                    }
                }
                let task = Self::create_task(tx, &parent_run, &DB::string(&parent,"queue")?, "workflow", resume).await?;
                (task, "ready".into())
            }
        };
        if let Some(wake) = group_wake {
            Self::stamp_group_wake(tx, &parent_run, &task_id, wake).await?;
        }
        Self::query("UPDATE workflow_run_waits SET task_backed=TRUE,task_id=$1,task_type='workflow',task_status=$2 WHERE workflow_run_id=$3 AND wait_id=$4 AND kind='child' AND status IN ('resolved','cancelled')")
            .bind(task_id).bind(task_status).bind(&parent_run).bind(format!("child:{call_id}")).execute(&mut **tx).await?;
        Ok(())
    }
    /// `startChildRetryIfAvailable`: when the call's retry policy has
    /// attempts left and the failure is retryable, the child instance starts
    /// a new run after the policy's backoff, and the parent keeps waiting on
    /// the same call. Returns whether a retry started.
    #[allow(clippy::too_many_arguments)]
    async fn start_child_retry(
        tx: &mut Transaction<'_, DB>,
        parent: &DB::Row,
        link: &DB::Row,
        call: &DB::Row,
        failed: &DB::Row,
        sequence: i64,
        call_id: &str,
        handed_over: bool,
    ) -> Result<bool> {
        let parent_run = DB::string(parent, "id")?;
        let failed_run = DB::string(failed, "id")?;
        // A cancelled child isn't started again: the new run wouldn't know of
        // the cancellation (Server #2088).
        if DB::optional_string(failed, "cancellation_request_command_id")?.is_some() {
            return Ok(false);
        }
        let parallel = super::selections::child_metadata(DB::optional_document_row(
            link,
            "parallel_group_path",
        )?)?;
        // The policy the parent recorded when it scheduled the call, or the
        // call's own when that event is in an earlier run.
        let mut scheduled = Value::Null;
        for row in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ChildWorkflowScheduled' ORDER BY sequence")
            .bind(&parent_run).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["sequence"] == sequence {
                scheduled = payload;
                break;
            }
        }
        let policy = if scheduled["retry_policy"].is_object() || scheduled["retry_policy"].is_array() {
            scheduled["retry_policy"].clone()
        } else {
            DB::optional_document_row(call, "retry_policy")?
                .filter(|policy| policy.is_object() || policy.is_array())
                .unwrap_or(Value::Null)
        };
        if policy.is_null() {
            return Ok(false);
        }
        let attempts = Self::scalar("SELECT COUNT(*) FROM workflow_links WHERE parent_workflow_run_id=$1 AND sequence=$2 AND link_type='child_workflow'")
            .bind(&parent_run).bind(sequence).fetch_one(&mut **tx).await?;
        if attempts >= super::child_retries::max_attempts(&policy) {
            return Ok(false);
        }
        let failure = Self::query("SELECT CASE WHEN non_retryable THEN 1 ELSE 0 END AS non_retryable_flag,exception_class FROM workflow_failures WHERE workflow_run_id=$1 ORDER BY created_at,id LIMIT 1")
            .bind(&failed_run).fetch_optional(&mut **tx).await?;
        let failure = match failure {
            Some(row) => Some((
                DB::number(&row, "non_retryable_flag")? != 0,
                super::failure_commands::recorded_class(DB::optional_string(&row, "exception_class")?),
            )),
            None => None,
        };
        let failed_event = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowFailed' ORDER BY sequence DESC LIMIT 1")
            .bind(&failed_run).fetch_optional(&mut **tx).await?;
        let failed_event = match failed_event {
            Some(row) => Some(DB::document_row(&row, "payload")?),
            None => None,
        };
        if super::child_retries::non_retryable(&policy, failure, failed_event.as_ref()) {
            return Ok(false);
        }
        // The first run's effective policy, which includes any namespace limit
        // captured at the child's start (server#1473). Older histories record
        // the same policy on both events.
        let mut first_started = Value::Null;
        for row in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ChildRunStarted' ORDER BY sequence")
            .bind(&parent_run).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["sequence"] == sequence && payload["child_run_number"] == 1 {
                first_started = payload;
                break;
            }
        }
        let timeout_policy = if first_started["timeout_policy"].is_object() { first_started["timeout_policy"].clone() }
            else if scheduled["timeout_policy"].is_object() { scheduled["timeout_policy"].clone() } else { Value::Null };
        let execution_timeout = timeout_policy["execution_timeout_seconds"].as_i64();
        let run_timeout = timeout_policy["run_timeout_seconds"].as_i64();
        let at = now();
        let backoff = super::child_retries::backoff_seconds(&policy, attempts);
        let available_at = super::child_retries::after(at, backoff).ok_or_else(|| {
            refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_child_retry_policy",
            )
        })?;
        let instance = DB::string(failed, "workflow_instance_id")?;
        // The latest run as a row: an aggregate of MySQL's unsigned column
        // does not decode as a signed integer.
        let latest = Self::query("SELECT run_number FROM workflow_runs WHERE workflow_instance_id=$1 ORDER BY run_number DESC LIMIT 1")
            .bind(&instance).fetch_one(&mut **tx).await?;
        let run_number = DB::number(&latest, "run_number")? + 1;
        // The execution deadline spans every attempt; each run gets its own.
        let execution_deadline = match DB::optional_instant(failed, "execution_deadline_at")? {
            Some(deadline) => Some(deadline),
            None => super::child_retries::deadline(at, execution_timeout)?,
        };
        let run_deadline = super::child_retries::deadline(at, run_timeout)?;
        let retry_run = id();
        Self::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,business_key,visibility_labels,status,compatibility,payload_codec,arguments,run_timeout_seconds,execution_deadline_at,run_deadline_at,connection,queue,started_at,last_progress_at,created_at,updated_at) SELECT $1,workflow_instance_id,$2,workflow_class,workflow_type,namespace,business_key,visibility_labels,'pending',compatibility,payload_codec,arguments,NULLIF($3,0),$4,$5,connection,queue,$6,$7,$8,$9 FROM workflow_runs WHERE id=$10")
            .bind(&retry_run).bind(run_number).bind(run_timeout.unwrap_or(0)).bind(DB::optional_time(execution_deadline)).bind(DB::optional_time(run_deadline))
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&failed_run)
            .execute(&mut **tx).await?;
        // The retry takes the failed run's memos and search attributes.
        let memos = Self::inheritable_memos(tx, &failed_run).await?;
        Self::inherit_visibility(tx, memos, &failed_run, &retry_run, &instance, at).await?;
        // Each placeholder appears once, in order, as MySQL's templates require.
        Self::query("UPDATE workflow_instances SET current_run_id=$1,run_count=CASE WHEN run_count>$2 THEN run_count ELSE $3 END,updated_at=$4 WHERE id=$5")
            .bind(&retry_run).bind(run_number).bind(run_number).bind(DB::bind_time(at)).bind(&instance).execute(&mut **tx).await?;
        let parent_close = DB::optional_string(link, "parent_close_policy")?.unwrap_or_else(|| "abandon".into());
        let retry_link = id();
        Self::query("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id,is_primary_parent,parent_close_policy,created_at,updated_at,parallel_group_path) VALUES ($1,'child_workflow',$2,$3,$4,$5,$6,TRUE,$7,$8,$9,$10)")
            .bind(&retry_link).bind(sequence).bind(DB::string(parent, "workflow_instance_id")?).bind(&parent_run).bind(&instance).bind(&retry_run)
            .bind(&parent_close).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .bind(parallel.get("parallel_group_path").map(DB::document)).execute(&mut **tx).await?;
        let workflow_type = DB::string(failed, "workflow_type")?;
        let workflow_class = DB::string(failed, "workflow_class")?;
        let deadlines = json!({"execution_timeout_seconds":execution_timeout,"run_timeout_seconds":run_timeout,
            "execution_deadline_at":execution_deadline.map(iso8601),"run_deadline_at":run_deadline.map(iso8601)});
        let retry = json!({"retry_attempt":attempts + 1,"retry_of_child_workflow_run_id":failed_run});
        let mut started = json!({"sequence":sequence,"workflow_link_id":retry_link,"child_call_id":call_id,
            "child_workflow_instance_id":instance,"child_workflow_run_id":retry_run,"child_workflow_class":workflow_class,
            "child_workflow_type":workflow_type,"child_run_number":run_number,"parent_close_policy":parent_close,
            "retry_backoff_seconds":backoff,"retry_policy":policy,"timeout_policy":timeout_policy});
        for source in [&retry, &deadlines] {
            for (field, value) in source.as_object().expect("an object") {
                started[field] = value.clone();
            }
        }
        // PHP records the parent's event without its null fields.
        if let Some(fields) = started.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        super::selections::merge(&mut started, &parallel);
        // `ChildRunHistory::recordRetryStarted`: a handed-over child's closed
        // parent records nothing; its supervisions move to the retry run.
        if handed_over {
            Self::follow_child_retry(tx, &parent_run, sequence, &instance, &retry_run, at).await?;
        } else {
            Self::append(tx, &parent_run, "ChildRunStarted", started, None, None).await?;
        }
        let mut child_started = json!({"workflow_class":workflow_class,"workflow_type":workflow_type,"workflow_instance_id":instance,
            "workflow_run_id":retry_run,"parent_workflow_instance_id":DB::string(parent, "workflow_instance_id")?,
            "parent_workflow_run_id":parent_run,"parent_sequence":sequence,"workflow_link_id":retry_link,"child_call_id":call_id,
            "retry_policy":policy,"timeout_policy":timeout_policy});
        for source in [&retry, &deadlines] {
            for (field, value) in source.as_object().expect("an object") {
                child_started[field] = value.clone();
            }
        }
        // Server #1201: a retried child keeps its allowance, derived from
        // the retry's own clocks.
        if let Some(allowance) = Self::timeout_cleanup_allowance(tx, &failed_run).await? {
            child_started[super::timeout_cleanup::STARTED_KEY] =
                super::timeout_cleanup::started_payload(allowance, execution_deadline, run_deadline);
        }
        let queue = DB::string(failed, "queue")?;
        Self::attach_workflow_contract(tx, &queue, &workflow_type, None, &mut child_started).await?;
        Self::append(tx, &retry_run, "WorkflowStarted", child_started, None, None).await?;
        let task = Self::create_initial_workflow_task(tx, &retry_run, &queue).await?;
        if backoff > 0 {
            Self::query("UPDATE workflow_tasks SET available_at=$1,ready_origin_at=$2 WHERE id=$3")
                .bind(DB::bind_time(available_at)).bind(DB::bind_time(available_at)).bind(&task).execute(&mut **tx).await?;
        }
        // `markChildCallRetryStarted`.
        let mut metadata = DB::optional_document_row(call, "metadata")?.filter(Value::is_object).unwrap_or_else(|| json!({}));
        metadata["child_call_id"] = json!(call_id);
        metadata["attempt_count"] = json!(attempts + 1);
        metadata["last_retry_of_child_workflow_run_id"] = json!(failed_run);
        metadata["last_retry_backoff_seconds"] = json!(backoff);
        Self::query("UPDATE workflow_child_calls SET resolved_child_instance_id=$1,resolved_child_run_id=$2,status='started',started_at=$3,metadata=$4,updated_at=$5 WHERE id=$6")
            .bind(&instance).bind(&retry_run).bind(DB::bind_time(at)).bind(DB::document(&metadata)).bind(DB::bind_time(at))
            .bind(DB::number(call, "id")?).execute(&mut **tx).await?;
        if !handed_over {
            tx.summary_changed(&parent_run);
        }
        Ok(true)
    }

    /// `ChildRetryStart::start` for a handed-over child: the parent that
    /// started it has continued as new and a later run of its chain still
    /// supervises it, so its failure is retried under the parent's recorded
    /// policy, with the same call and attempt count, as if the parent were
    /// open. Anything that does not match the parent's latest attempt of the
    /// call leaves the failure final.
    async fn retry_handed_over_child(
        tx: &mut Transaction<'_, DB>,
        parent: &DB::Row,
        link: &DB::Row,
        failed: &DB::Row,
        sequence: i64,
        original: &Value,
    ) -> Result<()> {
        let parent_run = DB::string(parent, "id")?;
        let failed_run = DB::string(failed, "id")?;
        let child_instance = DB::string(failed, "workflow_instance_id")?;
        if DB::string(link, "child_workflow_instance_id")? != child_instance
            || DB::string(parent, "workflow_instance_id")? != DB::string(link, "parent_workflow_instance_id")?
            || !Self::handed_over_child_supervised(tx, parent, sequence, &child_instance).await?
        {
            return Ok(());
        }
        // `ChildRunHistory::latestLinkForSequence`: only the call's latest
        // attempt is retried.
        let latest = Self::query("SELECT child_workflow_run_id FROM workflow_links WHERE parent_workflow_run_id=$1 AND sequence=$2 AND link_type='child_workflow' ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(&parent_run).bind(sequence).fetch_optional(&mut **tx).await?;
        if latest.map(|row| DB::string(&row, "child_workflow_run_id")).transpose()?.as_deref() != Some(failed_run.as_str()) {
            return Ok(());
        }
        let calls = Self::query("SELECT * FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2 LIMIT 2")
            .bind(&parent_run).bind(sequence).fetch_all(&mut **tx).await?;
        let [call] = calls.as_slice() else {
            return Ok(());
        };
        // The call's id, as an open parent's resolution reads it: a
        // continued or retried child names its first call.
        let call_id = if original["continued_from_run_id"].is_string() || original["retry_of_child_workflow_run_id"].is_string() {
            match original["child_call_id"].as_str() {
                Some(call_id) => call_id.to_owned(),
                None => return Ok(()),
            }
        } else {
            DB::string(link, "id")?
        };
        Self::start_child_retry(tx, parent, link, call, failed, sequence, &call_id, true).await?;
        Ok(())
    }
}
