//! Optional immediate polls carried by an already fenced task completion.
use super::{Result, RuntimeError, worker_poll_fence::{PollAdmission, WorkerPollFence}};
use axum::http::StatusCode;
use serde_json::{Value, json};

#[derive(Clone)]
pub(super) struct ActivityPoll {
    body: Value,
    fence: WorkerPollFence,
    protocol: String,
}

#[derive(Clone, Copy)]
pub(super) struct Config<'a> {
    pub(super) protocol: Option<&'a str>,
    pub(super) pages: super::history_pages::HistoryPages,
    pub(super) default_wait: u64,
}

#[derive(Clone)]
pub(super) struct WorkflowPoll {
    pub(super) body: Value,
    fence: WorkerPollFence,
    protocol: String,
    page: Option<i64>,
    encoding: Option<&'static str>,
    request: super::workflow_poll_requests::WorkflowPollRequest,
}

impl WorkflowPoll {
    fn can_replay(&self, mode: super::workflow_turns::Mode, answer: &Value) -> bool {
        !mode.negotiates() || answer["task"].get("workflow_task_turn").is_none()
            || (self.fence.workflow_turns && self.protocol.trim() == super::workflow_turns::PROTOCOL_VERSION)
    }
}

pub(super) enum Outcome {
    Declined,
    Empty,
    Leased(Value),
}

impl Outcome {
    pub(super) fn activity_response(self) -> Result<Option<Value>> {
        self.response(false, None)
    }

    pub(super) fn workflow_response(self, poll: Option<&WorkflowPoll>) -> Result<Option<Value>> {
        self.response(true, poll.and_then(|poll| poll.encoding))
    }

    // Called only after the completion commits. The receipt retains plain
    // original data; presentation and this response's clock are fresh.
    fn response(self, workflow: bool, encoding: Option<&'static str>) -> Result<Option<Value>> {
        Ok(match self {
            Self::Declined => None,
            Self::Empty => Some(json!({"leased":false})),
            Self::Leased(mut task) => {
                if workflow { super::history_pages::compress(&mut task, encoding)?; }
                let answer = leased_answer(task, super::store::capabilities_slot());
                let answer = if workflow { workflow_answer(answer) } else { super::store::activity_server_time("activity", answer) };
                Some(leased(answer))
            }
        })
    }
}

/// `{"task", "poll_status": "leased", "server_capabilities",
/// "protocol_version"}`, built from the values themselves. `json!` would
/// serialize a copy of each interpolated value, and a carried answer is built
/// while its completion holds the writer lock (Server #1683).
fn leased_answer(task: Value, capabilities: Value) -> Value {
    let mut answer = serde_json::Map::with_capacity(4);
    answer.insert("task".into(), task);
    answer.insert("poll_status".into(), json!("leased"));
    answer.insert("server_capabilities".into(), capabilities);
    answer.insert("protocol_version".into(), json!(super::WORKER_PROTOCOL_VERSION));
    Value::Object(answer)
}

/// A carried activity poll's leased answer, as `Outcome::response` builds it.
#[cfg(test)]
pub(super) fn bench_leased_activity(task: Value, capabilities: Value) -> Value {
    leased(super::store::activity_server_time("activity", leased_answer(task, capabilities)))
}

/// `{"leased": true, "answer": answer}`, without copying `answer`.
fn leased(answer: Value) -> Value {
    let mut carried = serde_json::Map::with_capacity(2);
    carried.insert("leased".into(), Value::Bool(true));
    carried.insert("answer".into(), answer);
    Value::Object(carried)
}

/// A completion's answer for its receipt: a copy without the `dropped`
/// carried poll answers, which the receipt does not keep. Only their places
/// are copied, so the caller's removal of each leaves the same field order as
/// removing it from a full copy.
pub(super) fn without_carried_answers(answer: &Value, dropped: &[&str]) -> Value {
    match answer {
        Value::Object(fields) => Value::Object(fields.iter().map(|(key, value)| {
            let kept = if dropped.contains(&key.as_str()) { Value::Null } else { value.clone() };
            (key.clone(), kept)
        }).collect()),
        other => other.clone(),
    }
}

/// The normal workflow poll and a committed carrier share presentation and
/// the response clock. Original lease, history and deadline fields stay put.
pub(super) fn workflow_answer(mut answer: Value) -> Value {
    if let Some(task) = answer["task"].as_object_mut() {
        task.insert("task_kind".into(), json!("workflow"));
        answer["server_time"] = json!(super::activity_lease_renewal::micros(super::store::now()));
    }
    answer
}

/// Presentation prepared inside a combined transition gets its observation
/// clock only after the enclosing commit; it never renews the task lease.
pub(super) fn refresh_workflow_clock(response: &mut Value) {
    if let Some(answer) = response.get_mut("workflow_poll").and_then(|poll| poll.get_mut("answer")) {
        *answer = workflow_answer(std::mem::take(answer));
    }
}

/// The activity counterpart of `refresh_workflow_clock`.
pub(super) fn refresh_activity_clock(response: &mut Value) {
    if let Some(answer) = response.get_mut("activity_poll").and_then(|poll| poll.get_mut("answer")) {
        *answer = super::store::activity_server_time("activity", std::mem::take(answer));
    }
}

// Request validation happens before claim_in. In particular, invalid_request
// from inside a claim can describe corrupt stored data, so it is not soft.
fn soft_refusal(error: &RuntimeError) -> bool {
    match error {
        RuntimeError::Refused { status: StatusCode::CONFLICT,
            reason: "worker_not_registered" | "task_queue_mismatch" | "poll_cached_task_expired", .. } => true,
        RuntimeError::Protocol { status: StatusCode::SERVICE_UNAVAILABLE, response } =>
            super::workflow_poll_requests::is_normalization_pending_response(response),
        RuntimeError::Protocol { status: StatusCode::CONFLICT, response } =>
            matches!(response["reason"].as_str(), Some("worker_draining" | "poll_request_task_kinds_conflict")),
        _ => false,
    }
}

fn activity_shape(poll: &Value, owner: &str) -> bool {
    let normalized = super::validation::request_fields(poll.clone());
    poll.as_object().is_some_and(|fields| fields.keys().all(|key|
        matches!(key.as_str(), "worker_id" | "task_queue" | "build_id" | "poll_request_id" | "timeout_seconds")))
        && poll["worker_id"].as_str() == Some(owner)
        && super::text(poll, "task_queue").is_ok()
        && super::text(poll, "poll_request_id").is_ok()
        && poll["poll_request_id"].as_str().is_some_and(|id| id.chars().count() <= 255)
        && normalized["poll_request_id"].as_str().is_some_and(|id| !id.is_empty())
        && super::validation::errors(&normalized, super::http::ACTIVITY_POLL_RULES).is_empty()
}

fn workflow_shape(poll: &Value, owner: &str) -> bool {
    let normalized = super::validation::request_fields(poll.clone());
    poll.as_object().is_some_and(|fields| fields.keys().all(|key|
        matches!(key.as_str(), "worker_id" | "task_queue" | "build_id" | "poll_request_id" | "timeout_seconds"
            | "history_page_size" | "accept_history_encoding" | "task_kinds")))
        && poll["worker_id"].as_str() == Some(owner)
        && super::text(poll, "task_queue").is_ok()
        && poll["poll_request_id"].as_str().is_some_and(|id| id.chars().count() <= 255)
        && normalized["poll_request_id"].as_str().is_some_and(|id| !id.is_empty())
        && super::validation::errors(&normalized, super::http::WORKFLOW_POLL_RULES).is_empty()
        && (poll["task_kinds"].is_null() || poll["task_kinds"].as_array().is_some_and(|kinds| kinds.len() == 1 && kinds[0] == "workflow"))
        && super::history_pages::requested_size(poll).is_ok()
        && super::history_pages::requested(poll).is_ok()
}

/// A completion's admitted activity and workflow carriers.
pub(super) type Carriers = (Option<ActivityPoll>, Option<WorkflowPoll>);

pub(super) fn paired_owners_match(activity: Option<&Value>, workflow: Option<&Value>, owner: &str) -> bool {
    activity.into_iter().chain(workflow).all(|poll| poll["worker_id"].as_str() == Some(owner))
}

store_methods! {
    /// A live activity receipt is a read, not another claim. Registration,
    /// receipt and lease are observed in one snapshot; expiry and all other
    /// non-replay states return to the ordinary locked poll path.
    pub(super) async fn replay_activity_poll_read_only(
        &self, body: &Value, fence: &WorkerPollFence,
    ) -> Result<Option<Value>> {
        let mut connection = self.pool.acquire().await?;
        self.replay_activity_poll_read_only_on(&mut connection, body, fence, false).await
    }

    /// [`replay_activity_poll_read_only`](Self::replay_activity_poll_read_only)
    /// on a connection the caller holds (a held poll's admission; Server #1355).
    pub(super) async fn replay_activity_poll_read_only_on(
        &self, connection: &mut DB::Connection, body: &Value, fence: &WorkerPollFence,
        allow_provisional: bool,
    ) -> Result<Option<Value>> {
        let owner = super::text(body, "worker_id")?;
        let request = super::text(body, "poll_request_id")?;
        let mut read = self.begin_read_on(connection).await?;
        if !self.worker_poll_fence_holds_in(&mut read, fence, owner).await? { return Ok(None); }
        let receipt = Self::query("SELECT p.*,t.status,t.attempt_count,t.lease_owner,t.lease_expires_at,t.payload AS delivery_task_payload FROM dw_poll_receipts p JOIN workflow_tasks t ON t.id=p.task_id WHERE p.worker_id=$1 AND p.kind='activity' AND p.request_id=$2 AND p.namespace=$3")
            .bind(owner).bind(request).bind(self.namespace.as_ref()).fetch_optional(&mut *read).await?;
        let Some(receipt) = receipt else { return Ok(None); };
        if DB::string(&receipt, "status")? != "leased"
            || DB::optional_string(&receipt, "lease_owner")?.as_deref() != Some(owner)
            || DB::optional_instant(&receipt, "lease_expires_at")?.is_none_or(|expires| expires <= super::store::now())
        { return Ok(None); }
        let response = DB::document_row(&receipt, "response")?;
        if !super::activity_deliveries::poll_receipt_matches::<DB>(&receipt, &response, allow_provisional)? {
            return Ok(None);
        }
        if response["task_id"].as_str() != Some(DB::string(&receipt, "task_id")?.as_str())
            || response["lease_owner"].as_str() != Some(owner)
            || response["attempt_number"].as_i64() != Some(DB::number(&receipt, "attempt")?)
        {
            return Err(super::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_poll_receipt"));
        }
        read.commit().await?;
        // Return original lease/deadline fields. The caller adds only its
        // fresh response clock; neither receipt replay nor caching renews it.
        Ok(Some(response))
    }

    /// A completion's carried polls, admitted before it queues for the
    /// writer lock, as an ordinary workflow-task completion admits them
    /// (Server #1683). Each claim re-checks its fence inside the transaction.
    /// Boxed where it is built, like the other group-commit entry points.
    pub(super) fn admit_completion_carriers<'a>(
        &'a self, body: &'a Value, config: Config<'a>,
    ) -> super::group_commit::BoxedTurn<'a, Carriers> {
        Box::pin(async move {
            let activity = body.get("activity_poll").cloned();
            let workflow = body.get("workflow_poll").cloned();
            if activity.is_none() && workflow.is_none() {
                return Ok((None, None));
            }
            let owner = super::text(body, "lease_owner")?;
            if !paired_owners_match(activity.as_ref(), workflow.as_ref(), owner) {
                return Ok((None, None));
            }
            Ok((self.admit_activity_carrier(activity, owner, config.protocol).await?,
                self.admit_workflow_carrier(workflow, owner, config).await?))
        })
    }

    pub(super) async fn admit_activity_carrier(
        &self, poll: Option<Value>, owner: &str, protocol: Option<&str>,
    ) -> Result<Option<ActivityPoll>> {
        let (Some(poll), Some(protocol)) = (poll, protocol) else { return Ok(None); };
        // A completion owner's role is not authority to poll as a different
        // worker. Do not even look up that other worker's admission state.
        if !activity_shape(&poll, owner) { return Ok(None); }
        let queue = super::text(&poll, "task_queue")?;
        if let Err(error) = self.refuse_draining_worker(owner, queue).await {
            return if soft_refusal(&error) { Ok(None) } else { Err(error) };
        }
        match self.admit_carried_worker_poll(owner, queue).await? {
            PollAdmission::Fenced(fence) => Ok(Some(ActivityPoll { body: poll, fence, protocol: protocol.to_owned() })),
            PollAdmission::Unregistered | PollAdmission::Stale => Ok(None),
        }
    }

    /// With `created`, the carrier claims only one of those tasks, in order,
    /// and never one from the queue (a completion asking for a continuation
    /// tail, Server #1181).
    pub(super) async fn claim_carried_activity(
        &self, tx: &mut super::transaction::Transaction<'_, DB>, poll: &ActivityPoll, completion_owner: &str,
        created: Option<&[String]>,
    ) -> Result<Outcome> {
        let owner = super::text(&poll.body, "worker_id")?;
        if owner != completion_owner { return Ok(Outcome::Declined); }
        let Some(registration) = self.fenced_claim_registration(tx,&poll.fence,owner).await? else {
            return Ok(Outcome::Declined);
        };
        // Validation work uses the workflow slot too. An unverifiable lease
        // deadline remains protected, rather than being treated as free.
        let at = super::store::now();
        let occupied = Self::query(occupied_workflow_slots_sql(DB::PHP_CONNECTION))
            .bind(self.namespace.as_ref()).bind(owner).bind(DB::bind_time(at))
            .bind(self.namespace.as_ref()).bind(owner).bind(DB::bind_time(at))
            .fetch_one(&mut **tx).await?;
        if DB::number(&occupied, "workflow_leases")? > 0 || DB::number(&occupied, "validation_leases")? > 0 {
            return Ok(Outcome::Declined);
        }
        let saved = tx.poll_savepoint().await?;
        let claimed = match created {
            None => self.claim_with_registration(tx, &poll.body, "activity", &poll.protocol, None, None, Some(registration)).await,
            Some(created) => self.claim_created_activity(tx, poll, owner, created, registration).await,
        };
        match claimed {
            Ok(task) => {
                tx.release_poll_claim().await?;
                Ok(task.map_or(Outcome::Empty, Outcome::Leased))
            }
            Err(error) => {
                tx.rollback_poll_claim(saved).await?;
                if soft_refusal(&error) { Ok(Outcome::Declined) } else { Err(error) }
            }
        }
    }

    /// The first of `created` this carrier can claim, each through the scoped
    /// `claim_only` target. A task of another kind, or one this worker cannot
    /// take, is skipped.
    async fn claim_created_activity(
        &self, tx: &mut super::transaction::Transaction<'_, DB>, poll: &ActivityPoll, owner: &str, created: &[String],
        registration: std::sync::Arc<DB::Row>,
    ) -> Result<Option<Value>> {
        let mut registration = Some(registration);
        for task_id in created {
            let registration = match registration.take() {
                Some(row) => row,
                None => match self.fenced_claim_registration(tx, &poll.fence, owner).await? {
                    Some(row) => row,
                    None => return Ok(None),
                },
            };
            let previous = tx.claim_only.replace(super::transaction::ClaimTarget {
                task_id: task_id.clone(), kind: "activity", observed_attempt: None, eligibility_digest: None });
            let claimed = self.claim_with_registration(tx, &poll.body, "activity", &poll.protocol, None, None, Some(registration)).await;
            tx.claim_only = previous;
            if let Some(task) = claimed? {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    /// Recover only the original carrier's still-live lease, without a claim.
    pub(super) async fn replay_carried_activity(&self, poll: &ActivityPoll) -> Result<Option<Value>> {
        match self.replay_activity_poll_read_only(&poll.body, &poll.fence).await? {
            Some(task) => Outcome::Leased(task).activity_response(),
            None => Ok(None),
        }
    }

    pub(super) async fn admit_workflow_carrier(
        &self, poll: Option<Value>, owner: &str, config: Config<'_>,
    ) -> Result<Option<WorkflowPoll>> {
        let (Some(poll), Some(protocol)) = (poll, config.protocol) else { return Ok(None); };
        if !workflow_shape(&poll, owner) { return Ok(None); }
        let queue = super::text(&poll, "task_queue")?;
        if let Err(error) = self.refuse_draining_worker(owner, queue).await {
            return if soft_refusal(&error) { Ok(None) } else { Err(error) };
        }
        let PollAdmission::Fenced(fence) = self.admit_carried_worker_poll(owner, queue).await? else { return Ok(None); };
        let request = self.workflow_poll_request(owner, queue,
            super::workflow_poll_requests::request_id(&poll).expect("validated poll request identity"),
            poll.get("poll_request_id").and_then(Value::as_str), config.default_wait, &["workflow"]).await?;
        let encoding = super::history_pages::requested(&poll)?;
        let page = config.pages.poll(super::history_pages::requested_size(&poll)?, encoding);
        Ok(Some(WorkflowPoll { body: poll, fence, protocol: protocol.to_owned(), page, encoding, request }))
    }

    /// Recover only the original carrier's still-live lease, without a claim.
    pub(super) async fn replay_carried_workflow(&self, poll: &WorkflowPoll) -> Result<Option<Value>> {
        let owner = super::text(&poll.body, "worker_id")?;
        let queue = super::text(&poll.body, "task_queue")?;
        let Some(answer) = self.replay_workflow_poll_read_only(&poll.request, owner, queue, &poll.fence).await? else {
            return Ok(None);
        };
        if !poll.can_replay(self.workflow_turn_mode, &answer) { return Ok(None); }
        let outcome = if answer["task"].is_object() { Outcome::Leased(answer["task"].clone()) } else { Outcome::Empty };
        outcome.workflow_response(Some(poll))
    }

    pub(super) async fn claim_carried_workflow(
        &self, tx: &mut super::transaction::Transaction<'_, DB>, poll: &WorkflowPoll, completion_owner: &str,
    ) -> Result<Outcome> {
        let owner = super::text(&poll.body, "worker_id")?;
        if owner != completion_owner { return Ok(Outcome::Declined); }
        let Some(registration) = self.fenced_claim_registration(tx,&poll.fence,owner).await? else {
            return Ok(Outcome::Declined);
        };
        let occupied = Self::scalar(occupied_activity_slots_sql(DB::PHP_CONNECTION))
            .bind(self.namespace.as_ref()).bind(owner).bind(DB::bind_time(super::store::now())).fetch_one(&mut **tx).await?;
        // An activity a replaced registration left behind isn't running in this
        // worker's slot (Server #2033).
        if occupied > 0 && self.occupied_activity_slots(tx, owner).await? > 0 { return Ok(Outcome::Declined); }
        let saved = tx.poll_savepoint().await?;
        let result: Result<Outcome> = async {
            // A preceding ordinary empty poll is already an answer for this
            // ID. A carrier must honor it instead of claiming past it.
            if let Some(answer) = self.replay_workflow_poll_in(tx, &poll.request, owner, super::text(&poll.body, "task_queue")?).await? {
                if !poll.can_replay(self.workflow_turn_mode, &answer) { return Ok(Outcome::Declined); }
                return Ok(if answer["task"].is_object() { Outcome::Leased(answer["task"].clone()) } else { Outcome::Empty });
            }
            let task = self.claim_with_registration(tx, &poll.body, "workflow", &poll.protocol, poll.page, Some(&poll.request), Some(registration)).await?;
            if let Some(task) = task {
                // The claim already remembered the lease under this request ID.
                Ok(Outcome::Leased(task))
            } else {
                // Keep the kind binding, but no new ordinary empty answer:
                // follow-up polling under this ID must see later arrivals.
                Ok(Outcome::Empty)
            }
        }.await;
        match result {
            Ok(outcome) => { tx.release_poll_claim().await?; Ok(outcome) }
            Err(error) => {
                tx.rollback_poll_claim(saved).await?;
                if soft_refusal(&error) { Ok(Outcome::Declined) } else { Err(error) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// Server #1683: the moved answers are exactly what `json!` built.
    #[test]
    fn carried_answers_match_their_copied_form() {
        let task = json!({"task_id":"t","history_events":[{"sequence":1,"payload":{"a":[1,2,{"b":null}]}}],"z":1,"a":2});
        let capabilities = json!({"z_last":true,"nested":{"y":[1,2],"x":"v"},"a_first":1});
        let built = super::leased_answer(task.clone(), capabilities.clone());
        let copied = json!({"task":task,"poll_status":"leased","server_capabilities":capabilities,
            "protocol_version":super::super::WORKER_PROTOCOL_VERSION});
        assert_eq!(serde_json::to_string(&built).unwrap(), serde_json::to_string(&copied).unwrap());
        let wrapped = super::leased(built.clone());
        assert_eq!(serde_json::to_string(&wrapped).unwrap(), serde_json::to_string(&json!({"leased":true,"answer":built})).unwrap());
        for answer in [
            json!({"task_id":"t","workflow_poll":{"leased":true},"outcome":"completed","activity_poll":{"x":1},"next_task_id":null}),
            json!({"workflow_poll":{"leased":true},"a":1,"b":2,"c":3}),
            json!({"a":1,"b":2,"activity_poll":{"x":1}}),
            json!({"a":1}),
        ] {
            for dropped in [&["workflow_poll", "activity_poll"][..], &["workflow_poll"][..]] {
                let mut full = answer.clone();
                let mut kept = super::without_carried_answers(&answer, dropped);
                for stored in [&mut full, &mut kept] {
                    let fields = stored.as_object_mut().unwrap();
                    for key in dropped {
                        fields.remove(*key);
                    }
                }
                assert_eq!(serde_json::to_string(&kept).unwrap(), serde_json::to_string(&full).unwrap(), "{dropped:?}");
            }
        }
    }

    use super::*;

    #[test]
    fn malformed_normalization_pending_faults_are_not_soft() {
        let RuntimeError::Protocol { response: valid, .. } = super::super::workflow_poll_requests::normalization_pending("original-id") else { unreachable!() };
        let admitted = |response| soft_refusal(&RuntimeError::Protocol { status: StatusCode::SERVICE_UNAVAILABLE, response });
        assert!(admitted(valid.clone()));
        for key in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(!admitted(missing), "missing {key} must propagate as a fault");
        }
        for (key, value) in [
            ("task", json!({"task_id":"unrelated-grant"})), ("message", json!("different")),
            ("retry_after_seconds", json!(0)), ("retry_after_seconds", json!(2)),
            ("retry_after_seconds", json!(1.0)), ("poll_request_id", json!("")),
            ("poll_request_id", json!(" \t")), ("poll_request_id", json!(" padded ")),
            ("poll_request_id", json!("x".repeat(256))), ("poll_request_id", json!(true)),
            ("retry_same_poll_request_id", json!(false)), ("retryable", json!(false)),
            ("claim_admitted", json!(true)), ("protocol_version", json!("1.20")),
        ] {
            let mut malformed = valid.clone();
            malformed[key] = value;
            assert!(!admitted(malformed), "malformed {key} must not become a successful decline");
        }
    }

    #[test]
    fn request_mismatch_is_declined_and_internal_claim_errors_are_not_soft() {
        let poll = json!({"worker_id":"owner","task_queue":"queue","poll_request_id":"request","timeout_seconds":0});
        assert!(activity_shape(&poll, "owner"));
        assert!(!activity_shape(&poll, "another-worker"));
        let mut extra = poll.clone();
        extra["unknown"] = json!(true);
        assert!(!activity_shape(&extra, "owner"));
        extra = poll.clone();
        extra["poll_request_id"] = json!("\u{200b}\u{feff}");
        assert!(!activity_shape(&extra, "owner"));
        extra = poll.clone();
        extra["poll_request_id"] = json!("λ".repeat(128));
        assert!(!activity_shape(&extra, "owner"), "native opaque activity IDs retain the existing UTF-8 byte bound");
        assert!(workflow_shape(&poll, "owner"));
        assert!(!workflow_shape(&poll, "other"));
        extra = poll.clone();
        extra["task_kinds"] = json!(["workflow","update_validation"]);
        assert!(!workflow_shape(&extra, "owner"));
        extra["task_kinds"] = json!({"0":"workflow"});
        assert!(!workflow_shape(&extra, "owner"));
        assert!(!soft_refusal(&sqlx::Error::PoolTimedOut.into()));
        assert!(!soft_refusal(&serde_json::from_str::<Value>("{").unwrap_err().into()));
        for reason in ["invalid_request", "task_attempt_exhausted", "history_event_exceeds_page_budget", "unsupported_stored_timestamp"] {
            assert!(!soft_refusal(&super::super::refuse(StatusCode::CONFLICT, reason)));
        }
        assert!(soft_refusal(&super::super::refuse(StatusCode::CONFLICT, "poll_cached_task_expired")));
        assert!(soft_refusal(&super::super::workflow_poll_requests::normalization_pending("original-id")));
        assert!(!soft_refusal(&super::super::refuse(StatusCode::CONFLICT, "workflow_poll_normalization_pending")));
        assert!(!soft_refusal(&super::super::refuse(StatusCode::INTERNAL_SERVER_ERROR, "workflow_poll_normalization_pending")));
        assert!(!soft_refusal(&RuntimeError::Protocol { status: StatusCode::SERVICE_UNAVAILABLE,
            response: json!({"reason":"workflow_poll_normalization_pending"}) }));
        assert!(!soft_refusal(&super::super::refuse(StatusCode::INTERNAL_SERVER_ERROR, "poll_cached_task_expired")));
    }
}

/// A worker's leased workflow and validation tasks (its workflow slot).
///
/// Without table statistics SQLite chose `workflow_tasks`' namespace index
/// here, counting through every retained task of the namespace on each
/// carried poll (Server #1671). On SQLite the unary `+` keeps namespace out of
/// index selection, so the count reads only leased tasks through the status
/// index. SQLite columns here use BINARY collation, so the comparison is
/// unchanged; MySQL and PostgreSQL keep the plain predicate.
pub(super) fn occupied_workflow_slots_sql(connection: &str) -> &'static str {
    match connection {
        "sqlite" => "SELECT (SELECT COUNT(*) FROM workflow_tasks WHERE +namespace=$1 AND lease_owner=$2 AND task_type='workflow' AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$3)) AS workflow_leases,(SELECT COUNT(*) FROM workflow_update_validation_tasks WHERE namespace=$4 AND lease_owner=$5 AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$6)) AS validation_leases",
        _ => "SELECT (SELECT COUNT(*) FROM workflow_tasks WHERE namespace=$1 AND lease_owner=$2 AND task_type='workflow' AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$3)) AS workflow_leases,(SELECT COUNT(*) FROM workflow_update_validation_tasks WHERE namespace=$4 AND lease_owner=$5 AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$6)) AS validation_leases",
    }
}

/// A worker's leased activity tasks; see [`occupied_workflow_slots_sql`].
pub(super) fn occupied_activity_slots_sql(connection: &str) -> &'static str {
    match connection {
        "sqlite" => "SELECT COUNT(*) FROM workflow_tasks WHERE +namespace=$1 AND lease_owner=$2 AND task_type='activity' AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$3)",
        _ => "SELECT COUNT(*) FROM workflow_tasks WHERE namespace=$1 AND lease_owner=$2 AND task_type='activity' AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$3)",
    }
}

/// The tasks [`occupied_activity_slots_sql`] counts.
pub(super) fn leased_activity_payloads_sql(connection: &str) -> &'static str {
    match connection {
        "sqlite" => "SELECT payload FROM workflow_tasks WHERE +namespace=$1 AND lease_owner=$2 AND task_type='activity' AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$3)",
        _ => "SELECT payload FROM workflow_tasks WHERE namespace=$1 AND lease_owner=$2 AND task_type='activity' AND status='leased' AND (lease_expires_at IS NULL OR lease_expires_at>$3)",
    }
}
