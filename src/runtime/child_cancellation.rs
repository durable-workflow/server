//! Published PHP's child cancellation cascade (Workflow 2.9.0
//! `ChildCancellation` and `WorkflowStub::attemptRequestCancellationFromParent`).
//! A parent that takes a cooperative cancellation while it waits on a child
//! whose policy is `try_cancel` or `wait_cancellation_completed` asks the child
//! to cancel, under the same root request and deadline. A waiting policy holds
//! the parent's delivery until the child closes.
use super::transaction::Transaction;
use super::{
    Result,
    backend::Backend,
    cooperative::{encode_command, timestamp},
    refuse,
    store::{Store, id, now},
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// How many levels of children one parent close may close through policies.
const MAX_POLICY_DEPTH: u8 = 32;

/// `ParentCloseCancellation::CLEANUP_TIMEOUT_SECONDS`.
const PARENT_CLOSE_CLEANUP_SECONDS: i64 = 600;

/// The policy a closing parent applies. A child started before 3.77.0 can hold
/// `request_cancel`, which closed it at once. It now gets the time to clean up
/// as well.
fn close_policy(stored: &str) -> &str {
    if stored == "request_cancel" { "request_cancellation" } else { stored }
}

/// Who asks a child to cancel: the command context, scope and source its
/// request records, and the run it names when it targets one.
struct Caller {
    context: Value,
    target_scope: &'static str,
    source: &'static str,
    requested: Option<String>,
}

/// A parent's request to a child: accepted or rejected, the command that
/// records it, and a refusal's diagnostics.
pub(super) struct RequestOutcome {
    pub(super) outcome: &'static str,
    pub(super) rejection: Option<&'static str>,
    pub(super) command_id: String,
    pub(super) diagnostics: Option<Value>,
}

/// The child at a delivery's sequence, from its consistent link.
pub(super) struct ChildBoundary {
    pub(super) child_instance: String,
    pub(super) child_run: String,
    pub(super) policy: String,
}

/// A child whose parent-close policy a closing run applies: one it started,
/// or one an earlier run of its continue-as-new chain handed to it.
struct PolicyTarget {
    /// The child's original link.
    link_id: String,
    sequence: Option<i64>,
    policy: String,
    child_instance: String,
    child_run: String,
    /// The run that started the child, which keys its child call.
    origin_run: String,
    handed_over: bool,
}

/// `CancellationContext::forDescendant`: the root's request, reason,
/// requester, source, request time and deadline, with the child appended to
/// the lineage under its own request id.
fn descendant(parent: &Value, request_id: &str, instance: &str, run: &str) -> Value {
    let mut lineage = parent["lineage"].as_array().cloned().unwrap_or_default();
    lineage.push(json!({"request_id": request_id, "workflow_instance_id": instance, "workflow_run_id": run}));
    json!({"schema": parent["schema"], "request_id": request_id, "root_request_id": parent["root_request_id"],
        "root_workflow_instance_id": parent["root_workflow_instance_id"], "root_workflow_run_id": parent["root_workflow_run_id"],
        "parent_request_id": parent["request_id"], "reason": parent["reason"], "requester": parent["requester"],
        "source": parent["source"], "requested_at": parent["requested_at"],
        "cleanup_deadline_at": parent["cleanup_deadline_at"], "lineage": lineage})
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
    /// The cancellation context of a run's current request, if any.
    pub(super) async fn current_cancellation_context(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<Value>> {
        let run = Self::query("SELECT cancellation_request_command_id FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut **tx).await?;
        let Some(request_id) = DB::optional_string(&run, "cancellation_request_command_id")? else {
            return Ok(None);
        };
        let event = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='CooperativeCancellationRequested' ORDER BY sequence LIMIT 1")
            .bind(run_id).bind(&request_id).fetch_optional(&mut **tx).await?;
        Ok(match event {
            Some(event) => Some(DB::document_row(&event, "payload")?["cancellation"].clone()),
            None => None,
        })
    }

    /// `ChildCancellation::prepare`, called under the parent's transition
    /// lock with the delivery's claimed task. Records the request to the
    /// child and its resolution once the child closes. Returns until when the
    /// delivery waits for the child, if it does.
    pub(super) async fn prepare_child_cancellation(
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        request_id: &str,
        parent_context: &Value,
        sequence: i64,
        boundary: &ChildBoundary,
        codec: Arc<Semaphore>,
    ) -> Result<Option<DateTime<Utc>>> {
        let parent_run = DB::string(task, "workflow_run_id")?;
        let task_id = DB::string(task, "id")?;
        let marks = Self::query("SELECT event_type,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type IN ('ChildCancellationRequested','ChildCancellationResolved')")
            .bind(&parent_run).bind(request_id).fetch_all(&mut **tx).await?;
        // The call is asked once. A child that continued as new since then
        // took the request along (Server #2088).
        let mut requested = None;
        let mut resolved = false;
        let mut begun = now();
        for mark in &marks {
            let payload = DB::document_row(mark, "payload")?;
            if payload["sequence"] == sequence && payload["child_workflow_instance_id"] == boundary.child_instance.as_str() {
                match DB::string(mark, "event_type")?.as_str() {
                    "ChildCancellationRequested" => {
                        begun = DB::instant(mark, "recorded_at")?;
                        requested = Some(payload);
                    }
                    _ => resolved = true,
                }
            }
        }
        // `ChildRunHistory` leaves out a timed-out child. The delivery then
        // waited for a child that had already ended (Server #2084).
        let mut terminal = Self::query(super::step_outcomes::RUN_CLOSURE_SQL)
            .bind(&boundary.child_run).fetch_optional(&mut **tx).await?;
        let snapshot = Self::task_snapshot(task)?;
        if requested.is_none() && terminal.is_none() {
            let RequestOutcome { outcome, rejection, .. } =
                Self::request_child_cancellation_from_parent(tx, boundary, parent_context, None, codec).await?;
            // A child whose history is too long for a cleanup has closed by
            // now, as one that ended before the delivery.
            terminal = Self::query(super::step_outcomes::RUN_CLOSURE_SQL)
                .bind(&boundary.child_run).fetch_optional(&mut **tx).await?;
            if terminal.is_none() {
                let mut payload = Self::child_cancellation_payload(tx, sequence, boundary, parent_context).await?;
                payload["request_outcome"] = json!(outcome);
                payload["rejection_reason"] = json!(rejection);
                payload["task"] = snapshot.clone();
                Self::append_by_command_id(tx, &parent_run, "ChildCancellationRequested", payload, Some(&task_id), request_id).await?;
            }
        }
        if let Some(terminal) = &terminal
            && !resolved
        {
            let kind = DB::string(terminal, "event_type")?;
            let mut payload = Self::child_cancellation_payload(tx, sequence, boundary, parent_context).await?;
            // It resolves the request the parent recorded, which the Go SDK
            // compares, and not the one a continued child derived from it.
            if let Some(requested) = requested.as_ref().filter(|requested| requested["request_outcome"] == "accepted") {
                for field in ["child_request_id", "child_root_request_id", "child_cleanup_deadline_at"] {
                    payload[field] = requested[field].clone();
                }
            }
            let (status, event_type) = super::step_outcomes::child_closure(&kind)
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "child_terminal_history_not_recorded"))?;
            payload["child_status"] = json!(status);
            payload["child_terminal_history_event_id"] = json!(DB::string(terminal, "id")?);
            payload["child_terminal_event_type"] = json!(event_type);
            payload["reason"] = DB::document_row(terminal, "payload")?["reason"].clone();
            payload["task"] = snapshot;
            Self::append_by_command_id(tx, &parent_run, "ChildCancellationResolved", payload, Some(&task_id), request_id).await?;
        }
        if boundary.policy != "wait_cancellation_completed" || terminal.is_some() {
            return Ok(None);
        }
        let ends = parent_context["cleanup_deadline_at"].as_str().and_then(|ends| DateTime::parse_from_rfc3339(ends).ok());
        Ok(ends.map(|ends| super::cleanup_lease::wait_limit(begun, ends.with_timezone(&Utc))).filter(|limit| now() < *limit))
    }

    /// The fields `ChildCancellationRequested` and `...Resolved` share: the
    /// parent's request and budget, and the child's current request.
    async fn child_cancellation_payload(
        tx: &mut Transaction<'_, DB>,
        sequence: i64,
        boundary: &ChildBoundary,
        parent: &Value,
    ) -> Result<Value> {
        let child = Self::current_cancellation_context(tx, &boundary.child_run).await?.unwrap_or(Value::Null);
        Ok(json!({"sequence": sequence, "policy": boundary.policy, "parent_request_id": parent["request_id"],
            "root_request_id": parent["root_request_id"], "cleanup_deadline_at": parent["cleanup_deadline_at"],
            "child_workflow_instance_id": boundary.child_instance, "child_workflow_run_id": boundary.child_run,
            "child_request_id": child["request_id"], "child_root_request_id": child["root_request_id"],
            "child_cleanup_deadline_at": child["cleanup_deadline_at"]}))
    }

    /// A group failure asks a try-cancel child to cooperate while the
    /// parent stays open. The failure event identifies the request's root.
    pub(super) async fn cancel_group_child(
        tx: &mut Transaction<'_, DB>,
        parent_run: &str,
        sibling: &super::all_groups::CancellationSibling,
        cause: &Value,
    ) -> Result<()> {
        use super::all_groups::cancellation_history_incomplete as incomplete;

        let call = Self::query("SELECT resolved_child_instance_id,resolved_child_run_id,metadata FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2 AND status IN ('scheduled','started')")
            .bind(parent_run).bind(sibling.sequence).fetch_optional(&mut **tx).await?.ok_or_else(incomplete)?;
        let recorded = DB::document_row(&call, "metadata")?;
        if recorded["child_call_id"] != sibling.identity.as_str() || recorded["cancellation_policy"] != "try_cancel" {
            return Err(incomplete());
        }
        let child_instance = DB::string(&call, "resolved_child_instance_id")?;
        let child_run = DB::string(&call, "resolved_child_run_id")?;
        let current = Self::current_child_run(tx, &child_run, &child_instance).await?.ok_or_else(incomplete)?;
        let boundary = ChildBoundary {
            child_instance,
            child_run: DB::string(&current, "id")?,
            policy: "try_cancel".into(),
        };
        let linked = Self::query("SELECT 1 FROM workflow_links WHERE parent_workflow_run_id=$1 AND sequence=$2 AND child_workflow_run_id=$3 AND child_workflow_instance_id=$4 AND link_type='child_workflow'")
            .bind(parent_run).bind(sibling.sequence).bind(&boundary.child_run).bind(&boundary.child_instance)
            .fetch_optional(&mut **tx).await?.is_some();
        if !linked {
            return Err(incomplete());
        }
        let sequence = cause["failure_event_sequence"].as_i64().ok_or_else(incomplete)?;
        let failure = Self::query("SELECT e.id,e.recorded_at,r.workflow_instance_id FROM workflow_history_events e JOIN workflow_runs r ON r.id=e.workflow_run_id WHERE e.workflow_run_id=$1 AND e.sequence=$2")
            .bind(parent_run).bind(sequence).fetch_one(&mut **tx).await?;
        let instance = DB::string(&failure, "workflow_instance_id")?;
        let origin = DB::string(&failure, "id")?;
        let at = DB::instant(&failure, "recorded_at")?;
        let context = json!({"schema": "durable-workflow.cancellation-context/v1", "request_id": origin,
            "root_request_id": origin, "root_workflow_instance_id": instance, "root_workflow_run_id": parent_run,
            "parent_request_id": null, "reason": "A member of the parallel group failed.",
            "requester": {"type": "workflow", "id": instance, "label": "Parallel group"},
            "source": "parallel_group", "requested_at": timestamp(at),
            "cleanup_deadline_at": timestamp(at + chrono::Duration::seconds(PARENT_CLOSE_CLEANUP_SECONDS)),
            "lineage": [{"request_id": origin, "workflow_instance_id": instance, "workflow_run_id": parent_run}]});
        let caller = json!({"caller": {"type": "workflow", "label": "Workflow"},
            "auth": {"status": "not_applicable", "method": "none"},
            "workflow": {"parent_instance_id": instance, "parent_run_id": parent_run,
                "sequence": sibling.sequence, "child_call_id": sibling.identity}});
        let result = Self::request_child_cancellation_from_parent(
            tx, &boundary, &context, Some(&caller), Arc::new(Semaphore::new(1)),
        ).await?;
        let mut payload = Self::child_cancellation_payload(tx, sibling.sequence, &boundary, &context).await?;
        payload["child_call_id"] = json!(sibling.identity);
        payload["request_outcome"] = json!(result.outcome);
        payload["rejection_reason"] = json!(result.rejection);
        payload["cancellation"] = context;
        super::selections::merge(&mut payload, &sibling.metadata);
        payload[super::group_cancellation::CAUSE] = cause.clone();
        Self::append(tx, parent_run, "ChildCancellationRequested", payload, None, None).await
    }

    /// Server #1800: a scope delivery asks an open child to cancel under
    /// the scope's request, as the workflow that started it. A child that
    /// already holds a request, whoever sent it, keeps it: it is being
    /// cancelled, and the delivery goes on.
    pub(super) async fn request_scoped_child_cancellation(
        tx: &mut Transaction<'_, DB>,
        boundary: &ChildBoundary,
        parent: &Value,
        caller: &Value,
    ) -> Result<()> {
        // For example an operator's, or one from a failed `cancel_remaining`
        // group of this parent (Server #2077).
        let existing = Self::current_cancellation_context(tx, &boundary.child_run).await?;
        if existing.is_some_and(|existing| existing["root_request_id"] != parent["root_request_id"]) {
            return Ok(());
        }
        let result = Self::request_child_cancellation_from_parent(tx, boundary, parent, Some(caller), Arc::new(Semaphore::new(1))).await?;
        if result.outcome != "accepted" {
            return Err(refuse(StatusCode::CONFLICT, "cancellation_scope_child_request_refused"));
        }
        Ok(())
    }

    /// `ParentClosePolicyEnforcer::enforce`: once a parent closes, each child
    /// still open under a policy other than `abandon` is handled in link
    /// order, and the parent records `ParentClosePolicyApplied` or
    /// `ParentClosePolicyFailed`:
    /// - `terminate` terminates the child, which applies the child's own
    ///   policies in turn;
    /// - `request_cancellation` asks the child to cancel under the parent's
    ///   cooperative request, once. A parent without one first records its
    ///   own policy-owned root (`ParentCloseCancellation::ensureOrigin`). A
    ///   child that has nothing to clean up closes as cancelled at once.
    ///
    /// The children the run started come first, then those an earlier run
    /// of its continue-as-new chain handed to it (`ChildSupervision`).
    pub(super) async fn enforce_parent_close_policies(tx: &mut Transaction<'_, DB>, parent: &DB::Row, closed_reason: &str, depth: u8) -> Result<()> {
        let parent_run = DB::string(parent, "id")?;
        let links = Self::query("SELECT workflow_links.* FROM workflow_links JOIN workflow_runs ON workflow_runs.id=workflow_links.child_workflow_run_id WHERE workflow_links.parent_workflow_run_id=$1 AND workflow_links.link_type='child_workflow' AND workflow_links.parent_close_policy IN ('request_cancel','terminate','request_cancellation') AND workflow_runs.status IN ('pending','running','waiting') ORDER BY workflow_links.sequence,workflow_links.id")
            .bind(&parent_run).fetch_all(&mut **tx).await?;
        let mut targets = Vec::with_capacity(links.len());
        for link in &links {
            targets.push(PolicyTarget {
                link_id: DB::string(link, "id")?,
                sequence: DB::optional_number(link, "sequence")?,
                policy: close_policy(&DB::string(link, "parent_close_policy")?).to_owned(),
                child_instance: DB::string(link, "child_workflow_instance_id")?,
                child_run: DB::string(link, "child_workflow_run_id")?,
                origin_run: parent_run.clone(),
                handed_over: false,
            });
        }
        // Then each open child an earlier run of its continue-as-new chain
        // handed to this run (workflow#868). It keeps its original link,
        // sequence, call and policy; this run only applies the policy, to
        // the child's current run.
        for child in Self::handed_over_children(tx, &parent_run).await? {
            targets.push(PolicyTarget {
                link_id: child.link_id,
                sequence: child.sequence,
                policy: close_policy(&child.policy).to_owned(),
                child_instance: child.child_instance,
                child_run: child.child_run,
                origin_run: child.origin_run,
                handed_over: true,
            });
        }
        let mut context = if targets.iter().any(|target| target.policy == "request_cancellation") {
            Self::current_cancellation_context(tx, &parent_run).await?
        } else {
            None
        };
        for target in targets {
            let child = if target.handed_over {
                match Self::current_child_run(tx, &target.child_run, &target.child_instance).await? {
                    Some(child) => child,
                    None => continue,
                }
            } else {
                Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&target.child_run).fetch_one(&mut **tx).await?
            };
            if !matches!(DB::string(&child, "status")?.as_str(), "pending" | "running" | "waiting") {
                continue;
            }
            let policy = target.policy.clone();
            let boundary = ChildBoundary {
                child_instance: target.child_instance.clone(),
                child_run: DB::string(&child, "id")?,
                policy: policy.clone(),
            };
            let reason = format!("Parent workflow closed ({closed_reason}); parent-close policy: {policy}.");
            let command = if policy == "terminate" {
                Some(super::cancellation::TerminalCommand::Terminate)
            } else if DB::optional_string(&child, "cancellation_request_command_id")?.is_none() && Self::nothing_to_clean_up(tx, &child).await? {
                Some(super::cancellation::TerminalCommand::Cancel)
            } else {
                None
            };
            if let Some(command) = command {
                let error = Box::pin(Self::close_child_for_policy(tx, &child, command, &reason, depth)).await?;
                let mut payload = json!({"child_instance_id": boundary.child_instance, "child_run_id": boundary.child_run,
                    "policy": policy, "reason": reason});
                if error.is_none()
                    && let Some(sequence) = target.sequence
                {
                    // `markChildCallClosedByParentPolicy`: the open call for
                    // this child is closed with the policy, whichever run the
                    // child continued into. The call stays keyed by the run
                    // that started the child.
                    let at = now();
                    Self::query("UPDATE workflow_child_calls SET status=$1,closed_reason=$2,closed_at=$3,updated_at=$4 WHERE parent_workflow_run_id=$5 AND sequence=$6 AND status IN ('scheduled','started')")
                        .bind(command.closed()).bind(command.closed()).bind(DB::bind_time(at)).bind(DB::bind_time(at))
                        .bind(&target.origin_run).bind(sequence)
                        .execute(&mut **tx).await?;
                }
                let kind = match error {
                    None => "ParentClosePolicyApplied",
                    Some(error) => {
                        payload["error"] = json!(error);
                        "ParentClosePolicyFailed"
                    }
                };
                Self::append(tx, &parent_run, kind, payload, None, None).await?;
                continue;
            }
            Self::apply_request_cancellation_policy(tx, parent, &target, &boundary, closed_reason, &mut context).await?;
        }
        Ok(())
    }

    /// The `request_cancellation` policy for one open child: once per
    /// child, under the parent's own request, or else under the root
    /// `ensureOrigin` records the first time it is needed (`context`).
    async fn apply_request_cancellation_policy(
        tx: &mut Transaction<'_, DB>,
        parent: &DB::Row,
        target: &PolicyTarget,
        boundary: &ChildBoundary,
        closed_reason: &str,
        context: &mut Option<Value>,
    ) -> Result<()> {
        let parent_run = DB::string(parent, "id")?;
        let applied = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ParentClosePolicyApplied'")
            .bind(&parent_run).fetch_all(&mut **tx).await?;
        let mut already = false;
        for event in &applied {
            let payload = DB::document_row(event, "payload")?;
            already |= payload["child_run_id"] == boundary.child_run.as_str() && payload["policy"] == "request_cancellation";
        }
        if already {
            return Ok(());
        }
        let reason = format!("Parent workflow closed ({closed_reason}); parent-close policy: request_cancellation.");
        // A parent with an accepted request keeps it as the root, even
        // one whose context is unavailable; otherwise it records its own.
        let mut failure = "cancellation_parent_context_unavailable";
        if context.is_none() && DB::optional_string(parent, "cancellation_request_command_id")?.is_none() {
            match Self::ensure_parent_close_origin(tx, &parent_run, &reason).await? {
                Some(origin) => *context = Some(origin),
                None => failure = "cancellation_parent_closure_unavailable",
            }
        }
        let Some(context) = context.as_ref() else {
            // PHP records the refused request, or the exception
            // `ensureOrigin` throws, as the policy's failure.
            let mut payload = json!({"child_instance_id": boundary.child_instance, "child_run_id": boundary.child_run,
                "policy": "request_cancellation", "reason": reason, "error": failure});
            if failure == "cancellation_parent_context_unavailable" {
                payload["request_diagnostics"] = json!({});
                payload["request_id"] = Value::Null;
                payload["cancellation"] = Value::Null;
            }
            Self::append(tx, &parent_run, "ParentClosePolicyFailed", payload, None, None).await?;
            return Ok(());
        };
        // `CommandContext::workflow`: the enforcer asks as the parent,
        // naming the child's original link and its sequence, also for a
        // child an earlier run of the chain started.
        let policy_caller = json!({"caller": {"type": "workflow", "label": "Workflow"},
            "auth": {"status": "not_applicable", "method": "none"},
            "workflow": {"parent_instance_id": DB::string(parent, "workflow_instance_id")?, "parent_run_id": parent_run,
                "sequence": target.sequence.unwrap_or(0), "child_call_id": target.link_id}});
        let requested =
            Self::request_child_cancellation_from_parent(tx, boundary, context, Some(&policy_caller), Arc::new(Semaphore::new(1))).await?;
        let mut payload = json!({"child_instance_id": boundary.child_instance, "child_run_id": boundary.child_run,
            "policy": "request_cancellation", "reason": reason});
        let kind = if requested.outcome == "accepted" {
            let child = Self::current_cancellation_context(tx, &boundary.child_run).await?.unwrap_or(Value::Null);
            payload["request_id"] = child["request_id"].clone();
            payload["cancellation"] = child;
            "ParentClosePolicyApplied"
        } else {
            // The rejected command's id, and its payload values as the
            // request's diagnostics (`CommandResult::payloadValues`).
            payload["error"] = json!(requested.rejection.unwrap_or("cancellation_request_rejected"));
            payload["request_diagnostics"] = requested.diagnostics.unwrap_or_else(|| json!({}));
            payload["request_id"] = json!(requested.command_id);
            payload["cancellation"] = Value::Null;
            "ParentClosePolicyFailed"
        };
        Self::append(tx, &parent_run, kind, payload, None, None).await?;
        Ok(())
    }

    /// `WorkflowStub::rejectCommand` for a refused request from a parent: a
    /// rejected `request_cancellation` command on the child at its next
    /// command sequence, with the requester's context and any diagnostics as
    /// its payload. Returns its id.
    async fn record_rejected_request(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        caller: &Caller,
        reason: &str,
        diagnostics: Option<Value>,
        codec: Arc<Semaphore>,
    ) -> Result<String> {
        let run_id = DB::string(run, "id")?;
        let sequence = DB::number(run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let blob = match diagnostics {
            Some(diagnostics) => Some(encode_command(diagnostics, codec).await?),
            None => None,
        };
        let command_id = id();
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,requested_workflow_run_id,resolved_workflow_run_id,command_type,target_scope,source,context,status,workflow_type,workflow_class,payload_codec,payload,rejection_reason,command_sequence,rejected_at) VALUES ($1,$2,$3,$4,$5,'request_cancellation',$6,$7,$8,'rejected',$9,$10,'avro',$11,$12,$13,$14)")
            .bind(&command_id).bind(DB::string(run, "workflow_instance_id")?).bind(&run_id).bind(caller.requested.as_deref()).bind(&run_id)
            .bind(caller.target_scope).bind(caller.source).bind(DB::document(&caller.context))
            .bind(DB::string(run, "workflow_type")?).bind(DB::string(run, "workflow_class")?)
            .bind(blob.as_deref()).bind(reason).bind(sequence).bind(DB::bind_time(now()))
            .execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(sequence).bind(&run_id).execute(&mut **tx).await?;
        tx.summary_changed(&run_id);
        Ok(command_id)
    }

    /// `ParentCloseCancellation::ensureOrigin`: a closed parent without a
    /// request of its own records one policy-owned root after its terminal
    /// event, requested at that event's time with a 600-second cleanup
    /// budget. Returns that root's context, recorded once per closed run, or
    /// nothing when the run has no timed terminal event
    /// (`cancellation_parent_closure_unavailable`).
    async fn ensure_parent_close_origin(tx: &mut Transaction<'_, DB>, parent_run: &str, reason: &str) -> Result<Option<Value>> {
        let Some(closure) = Self::query("SELECT id,sequence,event_type,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('WorkflowCompleted','WorkflowFailed','WorkflowCancelled','WorkflowTerminated','WorkflowTimedOut') ORDER BY sequence DESC LIMIT 1")
            .bind(parent_run).fetch_optional(&mut **tx).await?
        else {
            return Ok(None);
        };
        let Some(requested_at) = DB::optional_instant(&closure, "recorded_at")? else {
            return Ok(None);
        };
        let closure_sequence = DB::number(&closure, "sequence")?;
        let origin = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ParentCloseCancellationRequested' AND sequence>$2 ORDER BY sequence LIMIT 1")
            .bind(parent_run).bind(closure_sequence).fetch_optional(&mut **tx).await?;
        if let Some(origin) = origin {
            return Ok(Some(DB::document_row(&origin, "payload")?["cancellation"].clone()));
        }
        let instance = Self::query("SELECT workflow_instance_id FROM workflow_runs WHERE id=$1")
            .bind(parent_run).fetch_one(&mut **tx).await?;
        let instance = DB::string(&instance, "workflow_instance_id")?;
        let request_id = id();
        let context = json!({"schema": "durable-workflow.cancellation-context/v1", "request_id": request_id,
            "root_request_id": request_id, "root_workflow_instance_id": instance, "root_workflow_run_id": parent_run,
            "parent_request_id": null, "reason": reason,
            "requester": {"type": "workflow", "id": instance, "label": "Parent-close policy"},
            "source": "parent_close_policy", "requested_at": timestamp(requested_at),
            "cleanup_deadline_at": timestamp(requested_at + chrono::Duration::seconds(PARENT_CLOSE_CLEANUP_SECONDS)),
            "lineage": [{"request_id": request_id, "workflow_instance_id": instance, "workflow_run_id": parent_run}]});
        Self::append(tx, parent_run, "ParentCloseCancellationRequested", json!({
            "parent_terminal_history_event_id": DB::string(&closure, "id")?,
            "parent_terminal_event_type": DB::string(&closure, "event_type")?,
            "cancellation": context}), None, None).await?;
        Ok(Some(context))
    }

    /// `WorkflowStub::attemptCancel` and `attemptTerminate` as the enforcer
    /// calls them: a PHP API command on the child instance's current run,
    /// then the same close an HTTP cancel or terminate performs, which applies
    /// the child's own policies in turn. Returns the error the enforcer
    /// records instead when native cannot close that child yet, before
    /// anything is written; the parent's close still stands.
    pub(super) async fn close_child_for_policy(
        tx: &mut Transaction<'_, DB>,
        child: &DB::Row,
        command: super::cancellation::TerminalCommand,
        reason: &str,
        depth: u8,
    ) -> Result<Option<&'static str>> {
        let instance = DB::string(child, "workflow_instance_id")?;
        let Some(run) = Self::query("SELECT r.* FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1")
            .bind(&instance).fetch_optional(&mut **tx).await?
        else {
            return Ok(Some("instance_not_found"));
        };
        if !matches!(DB::string(&run, "status")?.as_str(), "pending" | "running" | "waiting") {
            return Ok(None);
        }
        let run_id = DB::string(&run, "id")?;
        let unavailable = command.propagation_unavailable();
        // Each level is one recursive close in this transaction. PHP has no
        // bound; native stops at a depth no ordinary workflow tree reaches.
        if depth >= MAX_POLICY_DEPTH {
            return Ok(Some(unavailable));
        }
        let (reason, blob) = super::cancellation::prepare_reason(&json!({"reason": reason}), Arc::new(Semaphore::new(1))).await?;
        let command_id = id();
        let command_sequence = DB::number(&run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let at = now();
        let context = json!({"caller": {"type": "php", "label": "PHP API"}, "auth": {"status": "not_applicable", "method": "none"}});
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,target_scope,source,status,outcome,workflow_type,payload_codec,payload,command_sequence,accepted_at,applied_at,context) VALUES ($1,$2,$3,$4,$5,'instance','php','accepted',$6,$7,'avro',$8,$9,$10,$11,$12)")
            .bind(&command_id).bind(&instance).bind(&run_id).bind(&run_id).bind(command.command_type()).bind(command.closed())
            .bind(DB::string(&run, "workflow_type")?).bind(blob.as_deref()).bind(command_sequence)
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::document(&context))
            .execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(command_sequence)
            .bind(&run_id)
            .execute(&mut **tx)
            .await?;
        Self::finish_close(tx, &run, command, &command_id, reason.as_deref(), at, depth + 1).await?;
        Ok(None)
    }

    /// Whether the run holds a cancellation request that its workflow hasn't
    /// seen, and that a continued run can take over (Server #2088). A run's
    /// timeout cleanup stays with the run that timed out.
    pub(super) async fn request_movable(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<bool> {
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else { return Ok(false) };
        Ok(DB::optional_number(run, "cancellation_delivery_sequence")?.is_none()
            && Self::delivered_in_scope(tx, &DB::string(run, "id")?, &request_id).await?.is_none()
            && Self::active_timeout_cleanup(tx, run).await?.is_none())
    }

    /// The run's cancellation, if it comes too late for a workflow that ends
    /// now (Server #2233): the workflow was never given it, so its own end
    /// counts, and the closing event keeps this. A run whose time is over
    /// times out all the same.
    pub(super) async fn cancellation_too_late(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<Option<Value>> {
        if !Self::request_movable(tx, run).await? || Self::cooperative_timeout_closing(tx, run, super::store::now()).await?.is_some() {
            return Ok(None);
        }
        let context = Self::current_cancellation_context(tx, &DB::string(run, "id")?).await?.unwrap_or(Value::Null);
        let request = Self::cancellation_request(run)?.unwrap_or(Value::Null);
        Ok(Some(json!({"request_id": request["request_id"], "requested_at": request["requested_at"], "reason": context["reason"]})))
    }

    /// Gives a run's request to the run it continued as. The continued run's
    /// request descends from the first one, as a child's request does, so the
    /// root and the cleanup deadline stay the same.
    pub(super) async fn move_cancellation_request(tx: &mut Transaction<'_, DB>, old: &str, instance: &str, next: &str) -> Result<()> {
        let unavailable = || refuse(StatusCode::CONFLICT, "cancellation_parent_context_unavailable");
        let context = Self::current_cancellation_context(tx, old).await?.ok_or_else(unavailable)?;
        let caller = json!({"caller": {"type": "workflow", "label": "Workflow"}, "auth": {"status": "not_applicable", "method": "none"},
            "workflow": {"continued_from_run_id": old}});
        let boundary = ChildBoundary { child_instance: instance.to_owned(), child_run: next.to_owned(), policy: "continue_as_new".into() };
        let moved = Self::request_child_cancellation_from_parent(tx, &boundary, &context, Some(&caller), Arc::new(Semaphore::new(1))).await?;
        if moved.outcome == "accepted" { Ok(()) } else { Err(unavailable()) }
    }

    /// `WorkflowStub::attemptRequestCancellationFromParent`: the child takes
    /// the parent's request as a descendant, with the root's deadline even if
    /// it has passed. A child that already has a request under the same root
    /// keeps it; one under another root refuses. Returns the outcome and
    /// rejection reason.
    ///
    /// The cascade loads the child's run, so its request targets that run as
    /// a PHP API command. A parent-close policy loads the child's instance
    /// and asks under `policy_caller`, the workflow command context.
    pub(super) async fn request_child_cancellation_from_parent(
        tx: &mut Transaction<'_, DB>,
        boundary: &ChildBoundary,
        parent: &Value,
        policy_caller: Option<&Value>,
        codec: Arc<Semaphore>,
    ) -> Result<RequestOutcome> {
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
            .bind(&boundary.child_run).fetch_one(&mut **tx).await?;
        // `CommandContext::phpApi`: the run-targeted stub's default context,
        // with no principal.
        let caller = match policy_caller {
            Some(caller) => Caller { context: caller.clone(), target_scope: "instance", source: "workflow", requested: None },
            None => Caller {
                context: json!({"caller": {"type": "php", "label": "PHP API"}, "auth": {"status": "not_applicable", "method": "none"}}),
                target_scope: "run",
                source: "php",
                requested: Some(boundary.child_run.clone()),
            },
        };
        // A request already accepted keeps its root: the same root is this
        // request, another one refuses, before the run's status is read.
        if let Some(existing_request) = DB::optional_string(&run, "cancellation_request_command_id")? {
            let existing = Self::current_cancellation_context(tx, &boundary.child_run).await?.unwrap_or(Value::Null);
            if existing["root_request_id"] == parent["root_request_id"] {
                return Ok(RequestOutcome { outcome: "accepted", rejection: None, command_id: existing_request, diagnostics: None });
            }
            let diagnostics = json!({"existing_request_id": existing_request, "existing_root_request_id": existing["root_request_id"],
                "existing_cleanup_deadline_at": DB::optional_instant(&run, "cancellation_deadline_at")?.map(timestamp),
                "incoming_root_request_id": parent["root_request_id"], "incoming_cleanup_deadline_at": parent["cleanup_deadline_at"]});
            let command_id = Self::record_rejected_request(tx, &run, &caller, "cancellation_root_conflict", Some(diagnostics.clone()), codec).await?;
            return Ok(RequestOutcome { outcome: "rejected", rejection: Some("cancellation_root_conflict"), command_id, diagnostics: Some(diagnostics) });
        }
        if !matches!(DB::string(&run, "status")?.as_str(), "pending" | "running" | "waiting") {
            let command_id = Self::record_rejected_request(tx, &run, &caller, "run_not_active", None, codec).await?;
            return Ok(RequestOutcome { outcome: "rejected", rejection: Some("run_not_active"), command_id, diagnostics: None });
        }
        // `ServiceOperationCancellation::unsupportedReason` (Server #1746): a
        // run waiting on a service call that cannot carry the request under
        // this root refuses it.
        if let Some(unsupported) = Self::nexus_cancellation_unsupported(tx, &run, parent["root_request_id"].as_str()).await? {
            let reason = super::service_calls::cancellation::NOT_SUPPORTED;
            let command_id = Self::record_rejected_request(tx, &run, &caller, reason, Some(unsupported.clone()), codec).await?;
            return Ok(RequestOutcome { outcome: "rejected", rejection: Some(reason), command_id, diagnostics: Some(unsupported) });
        }
        let deadline = parent["cleanup_deadline_at"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc))
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "cancellation_parent_context_unavailable"))?;
        let request_id = id();
        let at = now();
        let context = descendant(parent, &request_id, &boundary.child_instance, &boundary.child_run);
        let reason = parent["reason"].as_str().map(str::to_owned);
        let blob = encode_command(json!({"reason": reason, "cleanup_deadline_at": timestamp(deadline), "cancellation": context}), codec).await?;
        let sequence = DB::number(&run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,requested_workflow_run_id,resolved_workflow_run_id,command_type,target_scope,source,context,status,outcome,workflow_type,workflow_class,payload_codec,payload,command_sequence,accepted_at,applied_at) VALUES ($1,$2,$3,$4,$5,'request_cancellation',$6,$7,$8,'accepted','cancellation_requested',$9,$10,'avro',$11,$12,$13,$14)")
            .bind(&request_id).bind(&boundary.child_instance).bind(&boundary.child_run).bind(caller.requested.as_deref()).bind(&boundary.child_run)
            .bind(caller.target_scope).bind(caller.source).bind(DB::document(&caller.context)).bind(DB::string(&run, "workflow_type")?).bind(DB::string(&run, "workflow_class")?)
            .bind(&blob).bind(sequence).bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        // The child's own request time; its budget is the root's.
        Self::query("UPDATE workflow_runs SET cancellation_request_command_id=$1,cancellation_requested_at=$2,cancellation_deadline_at=$3,last_progress_at=$4,last_command_sequence=$5 WHERE id=$6")
            .bind(&request_id).bind(DB::bind_time(at)).bind(DB::bind_time(deadline)).bind(DB::bind_time(at)).bind(sequence)
            .bind(&boundary.child_run).execute(&mut **tx).await?;
        let mut payload = json!({"workflow_command_id": request_id, "workflow_instance_id": boundary.child_instance,
            "workflow_run_id": boundary.child_run, "command_type": "request_cancellation",
            "cleanup_deadline_at": timestamp(deadline), "cancellation": context});
        if let Some(reason) = reason {
            payload["reason"] = json!(reason);
        }
        Self::announce_cancellation(tx, &boundary.child_run, &DB::string(&run, "queue")?, &request_id, payload).await?;
        Ok(RequestOutcome { outcome: "accepted", rejection: None, command_id: request_id, diagnostics: None })
    }
}
