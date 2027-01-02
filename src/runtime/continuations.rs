//! Atomic continue-as-new. Received signals, pending updates and message
//! stream cursors move to the continued run like PHP, and the continued run
//! supervises the open children (`child_supervision`); everything else the
//! run has open stays with the closed predecessor.
use super::transaction::Transaction;
use super::{
    Result,
    backend::Backend,
    external_resolution::PreparedCommands, refuse,
    store::{MESSAGE_STREAM_SIGNAL, Store, id, now, reject_fields},
    wire,
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeSet, HashMap};

pub(super) const TARGET_BUILD_PROTOCOL_VERSION: &str = "1.21";
pub(super) const TARGET_BUILD_CAPABILITY: &str = "continue_as_new_target_build";
pub(super) const PROMOTED_BUILD_UNAVAILABLE: &str = "promoted_build_unavailable";
pub(super) const REFUSAL_FIELD: &str = "continue_as_new_refusal";

/// How many signals one statement moves to the next run, and about how many
/// bytes, because MySQL refuses a statement over `max_allowed_packet`.
const SIGNALS_TOGETHER: usize = 500;
const SIGNAL_BYTES_TOGETHER: usize = 1 << 20;

/// The default and largest run list page: the 1,024 runs the list answered
/// whole before it was paged (Server #1691).
pub(super) const RUN_PAGE_SIZE: usize = 1024;

/// One requested page of a workflow's runs.
pub(crate) struct RunPage {
    pub(crate) size: usize,
    /// Newest run first (`order=desc`) rather than oldest first.
    pub(crate) descending: bool,
    /// The page continues after this run number.
    pub(crate) after: Option<i64>,
}

impl RunPage {
    /// `page_size`, `order` (`asc`, the default, or `desc`) and
    /// `next_page_token`. A token continues only the order that issued it.
    pub(super) fn requested(query: &std::collections::HashMap<String, String>) -> Result<Self> {
        let page = super::list_pages::Page::requested(query, RUN_PAGE_SIZE)?;
        let descending = match query.get("order").map(|order| order.trim()).filter(|order| !order.is_empty()) {
            None | Some("asc") => false,
            Some("desc") => true,
            Some(_) => return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_order")),
        };
        let after = match page.after {
            None => None,
            Some(token) => Some(
                token
                    .strip_prefix(if descending { "desc:" } else { "asc:" })
                    .and_then(|number| number.parse::<u32>().ok())
                    .map(i64::from)
                    .ok_or_else(super::list_pages::invalid_token)?,
            ),
        };
        Ok(Self { size: page.size, descending, after })
    }

    fn token(&self, run_number: i64) -> String {
        super::list_pages::token(&format!("{}:{run_number}", if self.descending { "desc" } else { "asc" }))
    }
}

#[derive(Clone, Copy)]
enum TargetBuild {
    Inherited,
    Promoted,
}

fn target_build(command: &Value) -> Result<Option<TargetBuild>> {
    match command.get("target_build").map(Value::as_str) {
        None => Ok(None),
        Some(Some("inherited")) => Ok(Some(TargetBuild::Inherited)),
        Some(Some("promoted")) => Ok(Some(TargetBuild::Promoted)),
        Some(_) => Err(refuse_target("invalid_target_build", false)),
    }
}

pub(super) fn target_build_registration(manifest: &Value) -> bool {
    let capability = &manifest[TARGET_BUILD_CAPABILITY];
    capability["supported"] == true && capability["minimum_protocol_version"] == TARGET_BUILD_PROTOCOL_VERSION
}

pub(super) fn target_build_protocol(protocol: Option<&str>) -> bool {
    protocol.is_some_and(|version| [TARGET_BUILD_PROTOCOL_VERSION, super::workflow_turns::PROTOCOL_VERSION].contains(&version.trim()))
}

pub(super) fn refuse_target(reason: &'static str, retryable: bool) -> super::RuntimeError {
    super::RuntimeError::Protocol {
        status: if retryable { StatusCode::CONFLICT } else { StatusCode::UNPROCESSABLE_ENTITY },
        response: json!({"reason": reason, "retryable": retryable, "request_admitted": false}),
    }
}

pub(super) fn validate_target_build(command: &Value, protocol: Option<&str>) -> Result<()> {
    if target_build(command)?.is_some() && !target_build_protocol(protocol) {
        return Err(refuse_target("unsupported_target_build", false));
    }
    Ok(())
}

/// The signals that the worker had without the workflow taking them. Only the
/// worker knows: nothing is recorded when a wait takes one that was there before.
fn unread_signals(command: &Value) -> Result<BTreeSet<&str>> {
    match command.get("unread_signals") {
        None | Some(Value::Null) => Ok(BTreeSet::new()),
        Some(signals) => signals.as_array().and_then(|signals| signals.iter().map(Value::as_str).collect())
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_unread_signals")),
    }
}

pub(super) fn validate(
    command: &Value,
    protocol: Option<&str>,
    external: &PreparedCommands,
) -> Result<()> {
    validate_target_build(command, protocol)?;
    reject_fields(command, &["type", "arguments", "workflow_type", "queue", "target_build", "unread_signals"])?;
    unread_signals(command)?;
    for field in ["workflow_type", "queue"] {
        if command.get(field).is_some_and(|value| !value.is_null()) {
            super::text(command, field)?;
        }
    }
    if command.get("arguments").is_some_and(|value| !value.is_null()) {
        external.stored(command, "arguments")?;
    }
    Ok(())
}

/// A memo key, its stored value and its current portable value.
pub(super) type InheritedMemo = (String, Value, Option<Value>);

pub(super) struct ContinuedBuild {
    compatibility: Option<String>,
    transition: Option<Value>,
}

fn destination<DB: Backend>(run: &DB::Row, command: &Value, field: &str) -> Result<String> {
    match command.get(field) {
        Some(value) if !value.is_null() => Ok(super::text(command, field)?.to_owned()),
        _ => DB::string(run, field),
    }
}

fn observed_transition(started: &Value, linked_run: &str) -> Option<Value> {
    let transition = started.get("build_transition")?;
    if !matches!(transition["resolution"].as_str(), Some("inherited" | "promoted"))
        || ["from_compatibility", "to_compatibility"].iter()
            .any(|field| transition.get(field).is_none_or(|value| !value.is_null() && !value.is_string()))
    {
        return None;
    }
    Some(json!({
        "run_id": linked_run,
        "from_compatibility": transition["from_compatibility"],
        "to_compatibility": transition["to_compatibility"],
        "resolution": transition["resolution"],
    }))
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
    /// Check the registration of the lease owner under the same transition
    /// lock as completion and failure. Replacing a registration releases its
    /// leases before another incarnation can claim them.
    pub(super) async fn require_target_build_registration(
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        owner: &str,
    ) -> Result<()> {
        let worker = Self::query("SELECT capability_manifest FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2 AND task_queue=$3")
            .bind(DB::string(task, "namespace")?)
            .bind(owner)
            .bind(DB::string(task, "queue")?)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(worker) = worker
            && DB::optional_document_row(&worker, "capability_manifest")?
                .as_ref()
                .is_some_and(target_build_registration)
        {
            return Ok(());
        }
        Err(refuse_target("unsupported_target_build", false))
    }

    /// Server #2016: a refused promoted continuation waits out its fault
    /// backoff rather than spinning. A build-routing change that leaves a
    /// promoted build selected (a promotion, drain, resume or rollback) makes
    /// every parked retry in the namespace available at once, in the same
    /// transaction.
    /// The continuation can target another queue than its task's, so the
    /// whole namespace is woken; a retry that is still refused backs off
    /// again. Returns how many retries were woken.
    pub(super) async fn wake_promoted_build_refusals(tx: &mut Transaction<'_, DB>, namespace: &str) -> Result<usize> {
        let at = now();
        let parked = Self::query(
            "SELECT id,workflow_run_id,attempt_count,payload FROM workflow_tasks \
             WHERE status='ready' AND available_at>$1 AND namespace=$2 AND task_type='workflow' \
             AND lease_owner IS NULL AND repair_available_at IS NULL",
        )
            .bind(DB::bind_time(at)).bind(namespace).fetch_all(&mut **tx).await?;
        let mut woken = 0;
        for task in &parked {
            let Some(payload) = DB::optional_document_row(task, "payload")? else {
                continue;
            };
            let refusal = &payload[REFUSAL_FIELD];
            if refusal["reason"] != PROMOTED_BUILD_UNAVAILABLE
                || refusal["workflow_task_attempt"].as_i64() != Some(DB::number(task, "attempt_count")?)
            {
                continue;
            }
            Self::query("UPDATE workflow_tasks SET available_at=$1,updated_at=$2 WHERE id=$3 AND status='ready'")
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::string(task, "id")?)
                .execute(&mut **tx).await?;
            tx.summary_changed(&DB::string(task, "workflow_run_id")?);
            woken += 1;
        }
        Ok(woken)
    }

    /// The most recent workflow task is authoritative even when its claim
    /// cleared the marker. Older failed rows can still carry the same refusal.
    pub(super) async fn observed_continuation_refusal(&self, run: &str) -> Result<Value> {
        let Some(task) = Self::query(
            "SELECT t.id,t.status,t.attempt_count,t.available_at,t.payload,\
             r.status AS run_status,r.execution_deadline_at,r.run_deadline_at \
             FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id \
             WHERE r.id=$1 AND r.namespace=$2 AND t.namespace=$3 AND t.task_type='workflow' \
             ORDER BY t.created_at DESC,t.id DESC LIMIT 1",
        )
            .bind(run).bind(self.namespace.as_ref()).bind(self.namespace.as_ref())
            .fetch_optional(&self.pool).await?
        else {
            return Ok(Value::Null);
        };
        let status = DB::string(&task, "status")?;
        if !matches!(status.as_str(), "ready" | "failed" | "cancelled") {
            return Ok(Value::Null);
        }
        let Some(payload) = DB::optional_document_row(&task, "payload")? else {
            return Ok(Value::Null);
        };
        let refusal = &payload[REFUSAL_FIELD];
        let attempt = DB::number(&task, "attempt_count")?;
        if refusal["reason"] != PROMOTED_BUILD_UNAVAILABLE
            || refusal["workflow_task_attempt"].as_i64() != Some(attempt)
            || !refusal["recorded_at"].is_string()
        {
            return Ok(Value::Null);
        }
        let available_at = if status == "ready"
            && matches!(DB::string(&task, "run_status")?.as_str(), "pending" | "running" | "waiting")
        {
            let deadline = super::timeout_cleanup::earliest_hard_deadline(
                DB::optional_instant(&task, "execution_deadline_at")?,
                DB::optional_instant(&task, "run_deadline_at")?,
            );
            DB::optional_instant(&task, "available_at")?
                .filter(|available| deadline.is_none_or(|(_, deadline)| *available < deadline))
        } else {
            None
        };
        Ok(json!({
            "task_id": DB::string(&task, "id")?,
            "status": status,
            "available_at": super::task_queues::json_time(available_at),
            "workflow_task_attempt": attempt,
            "recorded_at": refusal["recorded_at"],
            "reason": PROMOTED_BUILD_UNAVAILABLE,
        }))
    }

    /// Read only the first event of an immediate continuation and its
    /// successor. A continued run starts at sequence 1, even when its
    /// predecessor had more events after closing. Inconsistent data can name
    /// two successors; choose one as Workflow's run resolution does, a live
    /// run first and then its run order, never by row order (Server #1425).
    pub(super) async fn observed_build_transitions(
        &self, run: &str, started: Option<&Value>, continued: bool,
    ) -> Result<Value> {
        let from_predecessor = started.and_then(|started| {
            let id = started["continued_from_run_id"].as_str().filter(|id| !id.is_empty())?;
            observed_transition(started, id)
        });
        let mut to_successor = None;
        if continued {
            let mut successors = Vec::new();
            for row in Self::query("SELECT r.id,r.run_number,r.status,r.started_at,r.created_at,h.payload FROM workflow_links l JOIN workflow_runs r ON r.id=l.child_workflow_run_id JOIN workflow_history_events h ON h.workflow_run_id=r.id AND h.sequence=1 AND h.event_type='WorkflowStarted' WHERE l.parent_workflow_run_id=$1 AND r.namespace=$2 AND l.link_type='continue_as_new' ORDER BY r.id LIMIT 64")
                .bind(run).bind(self.namespace.as_ref()).fetch_all(&self.pool).await?
            {
                let started = DB::document_row(&row, "payload")?;
                if started["continued_from_run_id"].as_str() != Some(run) {
                    continue;
                }
                let created = DB::optional_instant(&row, "created_at")?.map(|at| at.timestamp_millis());
                let resolved = super::workflow_import::ResolvedRun {
                    id: DB::string(&row, "id")?,
                    run_number: DB::number(&row, "run_number")?,
                    live: matches!(DB::string(&row, "status")?.as_str(), "pending" | "running" | "waiting"),
                    started: DB::optional_instant(&row, "started_at")?.map(|at| at.timestamp_millis()).or(created).unwrap_or(0),
                    created: created.unwrap_or(0),
                    continued_from: vec![run.to_owned()],
                    retry_of: Vec::new(),
                };
                successors.push((resolved, started));
            }
            if let Some((successor, started)) = successors.iter()
                .min_by(|(left, _), (right, _)| super::workflow_import::compare_successors(left, right))
            {
                to_successor = observed_transition(started, &successor.id);
            }
        }
        Ok(json!({"from_predecessor":from_predecessor,"to_successor":to_successor}))
    }

    /// `WorkflowController::runs`: one page of runs in run-number order, as
    /// PHP's `formatRunListEntry` renders them (Server #1691: paged instead
    /// of refusing chains over 1,024 runs). The current run is the highest
    /// numbered one, whichever page lists it.
    pub(super) async fn list_runs(&self, workflow: &str, page: &RunPage) -> Result<Value> {
        let current = Self::query("SELECT r.id FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE i.id=$1 AND i.namespace=$2 AND r.namespace=$3 ORDER BY r.run_number DESC LIMIT 1")
            .bind(workflow).bind(self.namespace.as_ref()).bind(self.namespace.as_ref()).fetch_optional(&self.pool).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let current = DB::string(&current, "id")?;
        macro_rules! runs_page {
            ($tail:literal) => {
                concat!("SELECT r.id,r.workflow_type,r.business_key,r.status,r.run_number,r.queue,r.compatibility,r.started_at,r.closed_at,r.import_source,r.import_id FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE i.id=$1 AND i.namespace=$2 AND r.namespace=$3", $tail)
            };
        }
        let limit = i64::try_from(page.size).unwrap_or(i64::MAX).saturating_add(1);
        let query = |sql| Self::query(sql).bind(workflow).bind(self.namespace.as_ref()).bind(self.namespace.as_ref());
        let mut rows = match (page.descending, page.after) {
            (false, None) => query(runs_page!(" ORDER BY r.run_number LIMIT $4")).bind(limit),
            (true, None) => query(runs_page!(" ORDER BY r.run_number DESC LIMIT $4")).bind(limit),
            (false, Some(after)) => query(runs_page!(" AND r.run_number>$4 ORDER BY r.run_number LIMIT $5")).bind(after).bind(limit),
            (true, Some(after)) => query(runs_page!(" AND r.run_number<$4 ORDER BY r.run_number DESC LIMIT $5")).bind(after).bind(limit),
        }
        .fetch_all(&self.pool)
        .await?;
        let more = rows.len() > page.size;
        rows.truncate(page.size);
        let next_page_token = match rows.last().filter(|_| more) {
            Some(last) => Some(page.token(DB::number(last, "run_number")?)),
            None => None,
        };
        let fleet = self.fleet_snapshots(super::store::now()).await?;
        let run_ids = rows.iter().map(|row| DB::string(row, "id")).collect::<Result<Vec<_>>>()?;
        let mut connection = self.pool.acquire().await?;
        let mut attention = self.task_attention_for_runs(&mut connection, &run_ids).await?;
        let run_statuses = rows.iter().zip(&run_ids)
            .map(|(row, run)| Ok((run.clone(), DB::string(row, "status")?)))
            .collect::<Result<Vec<_>>>()?;
        let mut timeout_cleanup = Self::timeout_cleanup_for_runs(&mut connection, &run_statuses).await?;
        drop(connection);
        let mut runs = Vec::with_capacity(rows.len());
        for (row, run) in rows.into_iter().zip(run_ids) {
            let task_attention = attention.remove(&run).unwrap_or(Value::Null);
            let status = DB::string(&row, "status")?;
            let queue = DB::optional_string(&row, "queue")?;
            let compatibility = DB::optional_string(&row, "compatibility")?;
            let required = compatibility.as_deref().map(str::trim).filter(|value| !value.is_empty());
            let (supported, reason) = super::run_diagnostics::fleet_supports(&fleet, required, queue.as_deref());
            let memo = self.run_memo(&run).await?;
            let mut entry = json!({"run_id":run,"run_number":DB::number(&row,"run_number")?,
                "workflow_type":DB::string(&row,"workflow_type")?,"business_key":DB::optional_string(&row,"business_key")?,
                "status":status,"status_bucket":super::visibility::status_bucket(&status)?,
                "is_terminal":matches!(status.as_str(), "completed" | "failed" | "cancelled" | "terminated"),
                "is_current_run":run == current,"task_queue":queue,"compatibility":compatibility,
                "compatibility_status":if supported { "compatible" } else { "no_compatible_worker" },
                "compatibility_supported_in_fleet":supported,"compatibility_fleet_reason":reason,
                "started_at":super::task_queues::json_time(DB::optional_instant(&row,"started_at")?),
                "closed_at":super::task_queues::json_time(DB::optional_instant(&row,"closed_at")?),"memo":memo,
                "task_attention": task_attention});
            // workflow#863: the observation's value; absent when none was recorded.
            if let Some(cleanup) = timeout_cleanup.remove(&run) {
                entry[super::timeout_cleanup::STARTED_KEY] = cleanup;
            }
            entry.as_object_mut().expect("run entry").extend(super::workflow_import::provenance::<DB>(&row)?);
            runs.push(entry);
        }
        Ok(json!({"workflow_id":workflow,"run_count":runs.len(),"runs":runs,"next_page_token":next_page_token}))
    }

    /// The memos `MemoUpsertService::inheritFromParent` copies from a run:
    /// each key and value, with its portable value when that is current.
    pub(super) async fn inheritable_memos(
        tx: &mut Transaction<'_, DB>,
        from: &str,
    ) -> Result<Vec<InheritedMemo>> {
        let rows = Self::query(DB::MEMO_READ)
            .bind(from)
            .fetch_all(&mut **tx)
            .await?;
        if rows.len() > super::memos::MAX_ENTRIES {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_memo_validation_failed",
            ));
        }
        let mut memos = Vec::with_capacity(rows.len());
        for memo in rows {
            let portable = if DB::optional_number(&memo, "portable_value_sequence")?
                == Some(DB::number(&memo, "upserted_at_sequence")?)
            {
                DB::optional_document_row(&memo, "portable_value")?
                    .filter(|value| value.is_object() || value.is_array())
            } else {
                None
            };
            memos.push((
                DB::string(&memo, "key")?,
                DB::document_row(&memo, "value")?,
                portable,
            ));
        }
        Ok(memos)
    }

    /// `inheritTypedVisibilityMetadata`: a new run takes these memos and
    /// the source run's search attributes, as inherited at sequence 1.
    /// Continue-as-new, a child's first run and a retried child's run do.
    pub(super) async fn inherit_visibility(
        tx: &mut Transaction<'_, DB>,
        memos: Vec<InheritedMemo>,
        from: &str,
        to: &str,
        instance: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        for (key, projection, portable) in memos {
            Self::query(DB::MEMO_INHERIT_INSERT)
                .bind(to).bind(instance).bind(key).bind(DB::document(&projection))
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(portable.as_ref().map(DB::document))
                .execute(&mut **tx).await?;
        }
        Self::query(DB::SEARCH_ATTRIBUTE_INHERIT)
            .bind(to).bind(instance).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(from)
            .execute(&mut **tx).await?;
        Ok(())
    }

    pub(super) async fn continued_build(
        &self, tx: &mut Transaction<'_, DB>, run: &DB::Row, command: &Value, protocol: Option<&str>,
    ) -> Result<ContinuedBuild> {
        let original = DB::optional_string(run, "compatibility")?;
        let target = target_build(command)?.unwrap_or(TargetBuild::Inherited);
        let (compatibility, resolution) = match target {
            TargetBuild::Inherited => (original.clone(), "inherited"),
            TargetBuild::Promoted => {
                let queue = destination::<DB>(run, command, "queue")?;
                let kind = destination::<DB>(run, command, "workflow_type")?;
                let build = Self::promoted_build_for_type(tx, self.namespace.as_ref(), &queue, &kind)
                    .await?.ok_or_else(|| refuse_target(PROMOTED_BUILD_UNAVAILABLE, true))?;
                (Some(build), "promoted")
            }
        };
        let transition = target_build_protocol(protocol).then(|| json!({
            "from_compatibility": original.as_deref().filter(|value| !value.trim().is_empty()),
            "to_compatibility": compatibility.as_deref().filter(|value| !value.trim().is_empty()),
            "resolution": resolution,
        }));
        Ok(ContinuedBuild { compatibility, transition })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn continue_run(
        &self,
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        command: &Value,
        sequence: i64,
        build: &ContinuedBuild,
        external: &PreparedCommands,
    ) -> Result<String> {
        let old = DB::string(run, "id")?;
        let workflow = DB::string(run, "workflow_instance_id")?;
        let instance = Self::query(
            "SELECT current_run_id FROM workflow_instances WHERE id=$1 AND namespace=$2",
        )
        .bind(&workflow)
        .bind(self.namespace.as_ref())
        .fetch_one(&mut **tx)
        .await?;
        if DB::string(&instance, "current_run_id")? != old {
            return Err(refuse(
                StatusCode::CONFLICT,
                "continue_as_new_run_not_current",
            ));
        }
        // Core settles the predecessor's open activities and timers before
        // its terminal event (Server #1193, workflow#1117). Its waits stay
        // with the closed predecessor. Its open children keep their links,
        // calls and policies, and the continued run supervises them and
        // applies those policies when the chain closes (Server #1184,
        // workflow#868). Message streams pass to the next run when the completion
        // records its stream acknowledgements. Durable output streams are
        // rows of their run and stay with the predecessor. Core touches
        // neither service calls nor query tasks: a call keeps the predecessor
        // as its caller (`ServiceCallWorkflowDelivery` skips a terminal
        // caller), and a query admitted against the predecessor is still
        // leased and answered from its history (continue-transfers fixture).
        // Core moves only open calls with the `workflow_run` binding to the
        // next run (`LinkedServiceCallCloser::advanceForContinuation`), and
        // so does Native (Server #1746), in this transaction once the
        // predecessor records its continuation below. A call linked to this
        // run through an `activity_execution` binding stays with the
        // predecessor, as in Core.
        let memos = Self::inheritable_memos(tx, &old).await?;
        // Validate the selected typed authority off the executor before any
        // successor mutation. Stale portable bytes retain the legacy fallback.
        super::memos::read_stored(self.memo_codec.clone(), memos.clone()).await?;
        let next = id();
        let link = id();
        let started = now();
        let number = DB::number(run, "run_number")?
            .checked_add(1)
            .filter(|number| *number <= i32::MAX as i64)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "run_sequence_exhausted"))?;
        let timeout = DB::optional_number(run, "run_timeout_seconds")?;
        let deadline = timeout
            .map(|seconds| {
                chrono::Duration::try_seconds(seconds)
                    .and_then(|duration| started.checked_add_signed(duration))
                    .ok_or_else(|| refuse(StatusCode::CONFLICT, "invalid_stored_run_timeout"))
            })
            .transpose()?;
        let arguments = if command.get("arguments").is_some_and(|value| !value.is_null()) {
            self.take_payload(tx, external, command, "arguments").await?
        } else {
            DB::string(run, "arguments")?
        };
        // `applyContinueAsNew`: the command may name a new workflow type and
        // queue. The type also becomes the run's and the instance's class.
        let kind = destination::<DB>(run, command, "workflow_type")?;
        let class = kind.clone();
        let queue = destination::<DB>(run, command, "queue")?;
        Self::query("INSERT INTO workflow_runs(id,workflow_instance_id,workflow_type,workflow_class,run_number,status,payload_codec,arguments,connection,queue,business_key,visibility_labels,compatibility,run_timeout_seconds,execution_deadline_at,run_deadline_at,started_at,created_at,updated_at,namespace,last_progress_at) SELECT $1,workflow_instance_id,$2,$3,$4,'pending',payload_codec,$5,connection,$6,business_key,visibility_labels,$7,run_timeout_seconds,execution_deadline_at,$8,$9,$10,$11,namespace,$12 FROM workflow_runs WHERE id=$13")
            .bind(&next).bind(&kind).bind(&class).bind(number).bind(&arguments).bind(&queue).bind(build.compatibility.as_deref()).bind(DB::optional_time(deadline))
            .bind(DB::bind_time(started)).bind(DB::bind_time(started))
            .bind(DB::bind_time(started)).bind(DB::bind_time(started)).bind(&old)
            .execute(&mut **tx).await?;
        Self::inherit_visibility(tx, memos, &old, &next, &workflow, started).await?;
        Self::query("UPDATE workflow_instances SET current_run_id=$1,run_count=$2,workflow_class=$3,updated_at=$4 WHERE id=$5")
            .bind(&next).bind(number).bind(&class).bind(DB::bind_time(started)).bind(&workflow).execute(&mut **tx).await?;
        Self::query("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id,is_primary_parent,parent_close_policy,created_at,updated_at) VALUES ($1,'continue_as_new',$2,$3,$4,$5,$6,TRUE,'abandon',$7,$8)")
            .bind(&link).bind(sequence).bind(&workflow).bind(&old).bind(&workflow).bind(&next)
            .bind(DB::bind_time(started)).bind(DB::bind_time(started)).execute(&mut **tx).await?;
        // The worker sessions that it used stay for the next run.
        Self::query("UPDATE dw_worker_session_runs SET workflow_run_id=$1 WHERE workflow_run_id=$2").bind(&next).bind(&old).execute(&mut **tx).await?;
        let parent = Self::continue_child_links(tx, &old, &next, number, &class, &kind, started).await?;
        let mut successor_started = json!({"workflow_class":class,"workflow_type":kind,
            "workflow_instance_id":workflow,"workflow_run_id":next});
        if let Some(transition) = &build.transition {
            successor_started["build_transition"] = transition.clone();
        }
        // Server #1201: the successor inherits the allowance; its execution
        // work deadline stays the original and its run clock is its own.
        if let Some(allowance) = Self::timeout_cleanup_allowance(tx, &old).await? {
            successor_started[super::timeout_cleanup::STARTED_KEY] = super::timeout_cleanup::started_payload(allowance,
                DB::optional_instant(run, "execution_deadline_at")?, deadline);
        }
        for (key, value) in [("continued_from_run_id", json!(old)), ("workflow_link_id", json!(link)),
            ("child_call_id", parent["child_call_id"].clone()), ("parent_workflow_instance_id", parent["parent_workflow_instance_id"].clone()),
            ("parent_workflow_run_id", parent["parent_workflow_run_id"].clone()), ("parent_sequence", parent["parent_sequence"].clone())] {
            successor_started[key] = value;
        }
        // Server #2240: attach the active worker contract for the successor's
        // type, queue, and build so updates succeed right after continue-as-new.
        let cohort = build
            .compatibility
            .as_deref()
            .map(str::trim)
            .filter(|pin| !pin.is_empty())
            .map(|pin| super::start_definition::Cohort::Build(pin.to_owned()));
        Self::attach_workflow_contract(tx, &queue, &kind, cohort.as_ref(), &mut successor_started).await?;
        Self::append(tx,&next,"WorkflowStarted",successor_started,None,None).await?;
        // Server #1143 (.github#243): a scheduled run's continuation is the
        // same scheduled execution, so it keeps the schedule origin. The
        // successor records the source's ScheduleTriggered unchanged, after
        // its start, where the scheduled run recorded it.
        if let Some(origin) = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ScheduleTriggered' ORDER BY sequence LIMIT 1")
            .bind(&old).fetch_optional(&mut **tx).await?
        {
            Self::append(tx, &next, "ScheduleTriggered", DB::document_row(&origin, "payload")?, None, None).await?;
        }
        Self::transfer_messages(tx, &old, &next, &workflow, unread_signals(command)?).await?;
        // `ChildSupervision::transferToContinuedRun`.
        Self::transfer_child_supervision(tx, self.namespace.as_ref(), &old, &next, started).await?;
        let task_id = DB::string(task, "id")?;
        Self::settle_closing_open_work(tx, &old, &task_id, started).await?;
        Self::query("UPDATE workflow_runs SET status='completed',closed_reason='continued',closed_at=$1,last_progress_at=$2 WHERE id=$3")
            .bind(DB::bind_time(started)).bind(DB::bind_time(started)).bind(&old).execute(&mut **tx).await?;
        let mut predecessor_closed = json!({"sequence":sequence,"continued_to_run_id":next,
            "continued_to_run_number":number,"workflow_link_id":link,"closed_reason":"continued","task":Self::task_snapshot(task)?});
        if let Some(transition) = &build.transition {
            predecessor_closed["build_transition"] = transition.clone();
        }
        let continued = Self::append_returning(tx,&old,"WorkflowContinuedAsNew",predecessor_closed,Some(&task_id),None).await?;
        Self::advance_service_calls_for_continuation(tx, run, &next, &continued, started).await?;
        // `PendingUpdateCloser::closeForTerminalRun`: updates already applied
        // but not completed stay with the predecessor and close there.
        Self::close_pending_updates(tx, &old, Some(task)).await?;
        let mut payload = json!({});
        if DB::document_row(task, "payload")?[super::workflow_turns::CLAIM_ORDINAL].is_i64() {
            payload[super::workflow_turns::ENROLLMENT] = json!(true);
        }
        let created = Self::create_task(tx, &next, &queue, "workflow", payload).await?;
        // Server #2088: the workflow hasn't seen its cancellation yet, so the
        // continued run takes the request, with the same root and deadline.
        if Self::request_movable(tx, run).await? {
            Self::move_cancellation_request(tx, &old, &workflow, &next).await?;
        }
        Ok(created)
    }

    /// `applyContinueAsNew` for a child run: the continued run stays its
    /// parent's child. Each parent link gets a link to the continued run. An
    /// open parent's child call follows it (`markChildCallContinued`), and
    /// the parent records `ChildRunStarted` for it. Returns the parent
    /// reference for the continued run's `WorkflowStarted`, all null for a
    /// run without a parent.
    #[allow(clippy::too_many_arguments)]
    async fn continue_child_links(
        tx: &mut Transaction<'_, DB>,
        old: &str,
        next: &str,
        number: i64,
        class: &str,
        kind: &str,
        started: chrono::DateTime<chrono::Utc>,
    ) -> Result<Value> {
        let original = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
            .bind(old).fetch_optional(&mut **tx).await?
            .map(|row| DB::document_row(&row, "payload"))
            .transpose()?
            .unwrap_or(Value::Null);
        let call_id = original["child_call_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let reference = match original["parent_workflow_run_id"]
            .as_str()
            .filter(|id| !id.is_empty())
        {
            None => {
                json!({"child_call_id":call_id,"parent_workflow_instance_id":null,"parent_workflow_run_id":null,"parent_sequence":null})
            }
            Some(parent_run) => json!({"child_call_id":call_id,
                "parent_workflow_instance_id":original["parent_workflow_instance_id"].as_str().unwrap_or(&original["workflow_instance_id"].as_str().unwrap_or_default()),
                "parent_workflow_run_id":parent_run,"parent_sequence":original["parent_sequence"].as_i64()}),
        };
        let links = Self::query("SELECT id,sequence,parent_workflow_run_id,child_workflow_instance_id,parent_close_policy,parallel_group_path FROM workflow_links WHERE child_workflow_run_id=$1 AND link_type='child_workflow' ORDER BY id")
            .bind(old).fetch_all(&mut **tx).await?;
        for parent_link in links {
            let link = id();
            Self::query("INSERT INTO workflow_links(id,link_type,sequence,parallel_group_path,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id,is_primary_parent,parent_close_policy,created_at,updated_at) SELECT $1,link_type,sequence,parallel_group_path,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,$2,is_primary_parent,parent_close_policy,$3,$4 FROM workflow_links WHERE id=$5")
                .bind(&link).bind(next).bind(DB::bind_time(started)).bind(DB::bind_time(started))
                .bind(DB::string(&parent_link, "id")?).execute(&mut **tx).await?;
            let parent_run = DB::optional_string(&parent_link, "parent_workflow_run_id")?.filter(|id| !id.is_empty());
            let (Some(parent_run), Some(sequence)) = (parent_run, DB::optional_number(&parent_link, "sequence")?) else {
                continue;
            };
            let open = Self::query("SELECT status FROM workflow_runs WHERE id=$1")
                .bind(&parent_run).fetch_optional(&mut **tx).await?
                .map(|row| DB::string(&row, "status"))
                .transpose()?
                .is_some_and(|status| matches!(status.as_str(), "pending" | "running" | "waiting"));
            if !open {
                continue;
            }
            let child_instance = DB::string(&parent_link, "child_workflow_instance_id")?;
            if let Some(call) = Self::query("SELECT id,metadata FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2 AND status NOT IN ('completed','cancelled','terminated','failed') ORDER BY id DESC LIMIT 1")
                .bind(&parent_run).bind(sequence).fetch_optional(&mut **tx).await?
            {
                let mut metadata = DB::optional_document_row(&call, "metadata")?
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let continued = metadata["continuation_count"].as_i64().unwrap_or(0) + 1;
                if let Some(call_id) = &call_id {
                    metadata["child_call_id"] = json!(call_id);
                }
                metadata["continuation_count"] = json!(continued);
                metadata["last_continued_from_child_workflow_run_id"] = json!(old);
                Self::query("UPDATE workflow_child_calls SET resolved_child_instance_id=$1,resolved_child_run_id=$2,status='started',started_at=$3,metadata=$4,updated_at=$5 WHERE id=$6")
                    .bind(&child_instance).bind(next).bind(DB::bind_time(started)).bind(DB::document(&metadata))
                    .bind(DB::bind_time(started)).bind(DB::number(&call, "id")?).execute(&mut **tx).await?;
            }
            let mut payload = json!({"sequence":sequence,"workflow_link_id":link,"child_call_id":call_id,
                "child_workflow_instance_id":child_instance,"child_workflow_run_id":next,
                "child_workflow_class":class,"child_workflow_type":kind,"child_run_number":number,
                "parent_close_policy":DB::string(&parent_link, "parent_close_policy")?});
            if call_id.is_none() {
                payload.as_object_mut().expect("an object").remove("child_call_id");
            }
            let parallel = super::selections::child_metadata(DB::optional_document_row(
                &parent_link,
                "parallel_group_path",
            )?)?;
            super::selections::merge(&mut payload, &parallel);
            // PHP projects the parent again (`projectRun`).
            tx.summary_changed(&parent_run);
            Self::append(tx, &parent_run, "ChildRunStarted", payload, None, None).await?;
        }
        Ok(reference)
    }

    /// Received signals and accepted updates that no task has applied move to the
    /// continued run in command order, and are recorded there again. So do the
    /// `unread` signals: a task has applied them, but the workflow hasn't taken
    /// them (Server #2429). The messages of a stream move with the stream.
    async fn transfer_messages(
        tx: &mut Transaction<'_, DB>,
        old: &str,
        next: &str,
        workflow: &str,
        mut unread: BTreeSet<&str>,
    ) -> Result<()> {
        // Only with its own accepted command: any other signal stays and is rejected
        // when the run closes. A wait that took one has left its sequence in it.
        let mut messages = Vec::new();
        for row in Self::query("SELECT s.* FROM workflow_signal_records s JOIN workflow_commands c ON c.id=s.workflow_command_id AND c.workflow_run_id=s.workflow_run_id AND c.command_type='signal' AND c.status='accepted' AND c.target_scope='instance' WHERE s.workflow_run_id=$1 AND s.target_scope='instance' AND s.signal_name<>$2 AND (s.status='received' AND s.closed_at IS NULL OR $3=1 AND s.status='applied' AND s.workflow_sequence IS NULL)")
            .bind(old).bind(MESSAGE_STREAM_SIGNAL).bind(i64::from(!unread.is_empty())).fetch_all(&mut **tx).await?
        {
            if unread.remove(DB::string(&row, "id")?.as_str()) || DB::string(&row, "status")? == "received" {
                messages.push((true, row));
            }
        }
        if !unread.is_empty() {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_unread_signals"));
        }
        for row in Self::query("SELECT * FROM workflow_updates WHERE workflow_run_id=$1 AND target_scope='instance' AND status='accepted' AND workflow_sequence IS NULL")
            .bind(old).fetch_all(&mut **tx).await?
        {
            messages.push((false, row));
        }
        // Command sequence (unsequenced last), then creation time, then id.
        let mut keyed = Vec::with_capacity(messages.len());
        for (signal, row) in messages {
            let key = (
                DB::optional_number(&row, "command_sequence")?.unwrap_or(i64::MAX),
                DB::optional_instant(&row, "created_at")?,
                DB::string(&row, "id")?,
            );
            keyed.push((key, signal, row));
        }
        keyed.sort_by(|left, right| left.0.cmp(&right.0));
        let (mut signals, mut bytes) = (Vec::new(), 0);
        for (_, signal, row) in keyed {
            let update = if signal {
                bytes += DB::optional_string(&row, "arguments")?.map_or(0, |arguments| arguments.len());
                signals.push(row);
                if signals.len() < SIGNALS_TOGETHER && bytes < SIGNAL_BYTES_TOGETHER {
                    continue;
                }
                None
            } else {
                Some(row)
            };
            Self::transfer_signals(tx, &std::mem::take(&mut signals), next, workflow).await?;
            bytes = 0;
            if let Some(update) = update {
                Self::transfer_update(tx, &update, next, workflow).await?;
            }
        }
        Self::transfer_signals(tx, &signals, next, workflow).await
    }

    /// Each statement moves the whole group: a loop over 10,000 signals held the
    /// Server's lock for 13 seconds on MySQL (Server #2430). The next run has no
    /// wait yet that one of them could end. What moves doesn't count towards the
    /// completion's limit (`Meter::ends_run`), so it isn't charged here.
    async fn transfer_signals(tx: &mut Transaction<'_, DB>, signals: &[DB::Row], next: &str, workflow: &str) -> Result<()> {
        if signals.is_empty() {
            return Ok(());
        }
        let ids = signals.iter().map(|signal| DB::string(signal, "workflow_command_id")).collect::<Result<Vec<_>>>()?;
        let sql = |text: &str| super::sql_text::Sql::new(text, DB::NAME == "MySQL");
        let mut records = sql("UPDATE workflow_signal_records SET signal_wait_id=CONCAT('signal-command:',workflow_command_id),status='received',applied_at=NULL,closed_at=NULL,workflow_run_id=");
        records.text(next).push(",resolved_workflow_run_id=").text(next).push(" WHERE workflow_command_id IN ").list(&ids);
        records.query::<DB>().execute(&mut **tx).await?;
        let mut commands = sql("UPDATE workflow_commands SET applied_at=NULL,workflow_run_id=");
        commands.text(next).push(",resolved_workflow_run_id=").text(next).push(" WHERE id IN ").list(&ids);
        commands.query::<DB>().execute(&mut **tx).await?;
        let mut read = sql("SELECT * FROM workflow_commands WHERE id IN ");
        read.list(&ids);
        let mut commands = HashMap::new();
        for command in read.query::<DB>().fetch_all(&mut **tx).await? {
            commands.insert(DB::string(&command, "id")?, command);
        }
        let at = Self::event_time(tx, next, now()).await?;
        let sequences = Self::allocate_history_sequences(tx, next, signals.len(), at).await?;
        let mut events = sql("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,workflow_command_id,recorded_at) VALUES ");
        for (index, ((signal, command_id), sequence)) in signals.iter().zip(&ids).zip(sequences).enumerate() {
            let name = DB::string(signal, "signal_name")?;
            let mut payload = json!({"workflow_command_id":command_id,"signal_id":DB::string(signal, "id")?,
                "workflow_instance_id":workflow,"workflow_run_id":next,
                "signal_name":name,"signal_wait_id":format!("signal-command:{command_id}")});
            if let Some(arguments) = DB::optional_string(signal, "arguments")? {
                payload["arguments"] = wire(&arguments);
            }
            if let Some(codec) = DB::optional_string(signal, "payload_codec")? {
                payload["payload_codec"] = json!(codec);
            }
            payload["command"] = Self::snapshot_of(&commands[command_id], Some(name))?;
            events.push(if index == 0 { "(" } else { ",(" }).text(&id()).push(",").text(next).push(",").number(sequence)
                .push(",'SignalReceived',").document(payload).push(",").text(command_id).push(",").time(at).push(")");
        }
        events.query::<DB>().execute(&mut **tx).await?;
        tx.summary_changed(next);
        Ok(())
    }

    async fn transfer_update(
        tx: &mut Transaction<'_, DB>,
        update: &DB::Row,
        next: &str,
        workflow: &str,
    ) -> Result<()> {
        let update_id = DB::string(update, "id")?;
        Self::query("UPDATE workflow_updates SET workflow_run_id=$1,resolved_workflow_run_id=$2 WHERE id=$3")
            .bind(next).bind(next).bind(&update_id).execute(&mut **tx).await?;
        let command_id = DB::optional_string(update, "workflow_command_id")?;
        let command = match &command_id {
            Some(command_id) => {
                Self::query("SELECT command_type,status FROM workflow_commands WHERE id=$1")
                    .bind(command_id)
                    .fetch_optional(&mut **tx)
                    .await?
            }
            None => None,
        };
        let command_id = match command {
            Some(command) => {
                let id = command_id.expect("a found command has an id");
                if DB::string(&command, "command_type")? == "update"
                    && DB::string(&command, "status")? == "accepted"
                {
                    Self::query("UPDATE workflow_commands SET workflow_run_id=$1,resolved_workflow_run_id=$2 WHERE id=$3")
                        .bind(next).bind(next).bind(&id).execute(&mut **tx).await?;
                }
                Some(id)
            }
            None => None,
        };
        let payload = json!({"workflow_command_id":command_id,"update_id":update_id,
            "workflow_instance_id":workflow,"workflow_run_id":next,
            "update_name":DB::string(update, "update_name")?,
            "arguments":DB::optional_string(update, "arguments")?.as_deref().map(wire)});
        Self::append(
            tx,
            next,
            "UpdateAccepted",
            payload,
            None,
            command_id.as_deref(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_signals_are_a_list_of_ids() {
        for (given, ids) in [(json!({}), vec![]), (json!({"unread_signals": null}), vec![]), (json!({"unread_signals": ["b", "a", "b"]}), vec!["a", "b"])] {
            assert_eq!(unread_signals(&given).unwrap().into_iter().collect::<Vec<_>>(), ids, "{given}");
        }
        for wrong in [json!("a"), json!({}), json!([1]), json!(["a", null])] {
            assert!(unread_signals(&json!({"unread_signals": wrong})).is_err(), "{wrong}");
        }
    }
}
