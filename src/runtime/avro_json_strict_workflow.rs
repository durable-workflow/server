//! Strict Avro JSON workflow workers (Server #1598, W3).
//!
//! A registration that carries `avro_json_strict_v1` and lists workflow
//! types, on a server with `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED`,
//! is never sent binary Avro on any workflow-task surface. Eligibility is
//! decided at claim: before a strict registration leases a workflow task,
//! an update validation or a query, the run's history (through the claim's
//! sequence) and the task's own arguments must convert to Avro JSON within
//! the bounds. A workflow task that does not is marked strict-ineligible
//! with its reason and left ready for a binary-capable worker; a sticky one
//! returns to its normal queue. A per-run watermark records the history
//! already checked, so a claim converts only events it has not seen. A
//! response that still cannot be projected after the claim (codec
//! contention, a replaced registration, a first page that cannot fit) is
//! released with no attempt spent. Strict mode never fails user work.
//! See `docs/contracts/avro-json-strict-mode.md`.

use super::{
    Result, RuntimeError,
    avro_json_strict::{Decline, Declines, Limits, MARK_KEY, Reason, mark},
    avro_json_workflow_egress::{self as egress, Bounds},
    refuse,
    transaction::Transaction,
};
use crate::codec::ValueCodec;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// How many runs the process-local watermark remembers before it starts
/// over. Forgetting a run only costs one more check of its history.
const WATERMARK_RUNS: usize = 100_000;
/// How long a strict projection waits for the codec permit before it
/// declines the delivery as transient.
pub(super) const CODEC_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// History events a claim-time check reads per page.
const CHECK_PAGE: i64 = 200;

/// The highest history sequence of each run already checked against the
/// current bounds. History is append-only, so a checked prefix stays valid;
/// a change of bounds starts the run over.
#[derive(Clone, Default)]
pub(super) struct Watermarks(Arc<Mutex<HashMap<String, (i64, Limits)>>>);

impl Watermarks {
    fn checked_through(&self, run_id: &str, limits: Limits) -> i64 {
        let runs = self.0.lock().unwrap_or_else(|error| error.into_inner());
        match runs.get(run_id) {
            Some((through, recorded)) if *recorded == limits => *through,
            _ => 0,
        }
    }

    fn record(&self, run_id: &str, through: i64, limits: Limits) {
        let mut runs = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if runs.len() >= WATERMARK_RUNS && !runs.contains_key(run_id) {
            runs.clear();
        }
        let entry = runs.entry(run_id.to_owned()).or_insert((0, limits));
        if entry.1 != limits || entry.0 < through {
            *entry = (through, limits);
        }
    }
}

/// The store's view of the workflow phase, present only while
/// `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` is on.
#[derive(Clone)]
pub(super) struct Config {
    structural: Option<usize>,
    watermarks: Watermarks,
    declines: Declines,
}

impl Config {
    pub(super) fn new(structural: Option<usize>, declines: Declines) -> Self {
        Self { structural, watermarks: Watermarks::default(), declines }
    }

    pub(super) fn limits(&self) -> Limits {
        Limits::new(super::payload_limits::max_payload_bytes(), self.structural)
    }

    pub(super) fn declines(&self) -> &Declines {
        &self.declines
    }
}

/// The deterministic workflow-phase reason for a projection failure, or
/// `None` for one a later attempt may not repeat.
pub(super) const fn deterministic(reason: egress::Reason) -> Option<Reason> {
    match reason {
        egress::Reason::NotInline => Some(Reason::HistoryNotInline),
        egress::Reason::NotValue => Some(Reason::HistoryNotValue),
        egress::Reason::PayloadOverBudget => Some(Reason::HistoryOverBudget),
        egress::Reason::ResponseOverBudget => Some(Reason::ResponseOverBudget),
        egress::Reason::Authority | egress::Reason::Unavailable => None,
    }
}

/// The decline a projection failure means for a strict worker.
pub(super) const fn decline(reason: egress::Reason) -> Decline {
    match deterministic(reason) {
        Some(reason) => Decline::Deterministic(reason),
        None => Decline::Transient,
    }
}

/// Whether `value` (an event, or a task's own arguments) converts within
/// `limits`: every payload inline, a Value, within the inline bound, and
/// the converted value within the response bound.
pub(super) fn check(value: &Value, limits: Limits, codec: &ValueCodec) -> std::result::Result<(), Decline> {
    let bounds = Bounds { inline_bytes: limits.inline_bytes, response_bytes: limits.payload_bytes };
    let mut copy = value.clone();
    egress::convert(&mut copy, bounds, codec).map_err(decline)?;
    egress::size_within(&copy, limits.payload_bytes).ok_or(Decline::Deterministic(Reason::HistoryOverBudget))?;
    Ok(())
}

/// `check` on each value, on the blocking pool: a conversion walks nested
/// Values recursively and must not run on a claim's async stack.
async fn check_all(values: Vec<Value>, limits: Limits) -> std::result::Result<(), Decline> {
    tokio::task::spawn_blocking(move || {
        let codec = ValueCodec::new().map_err(|_| Decline::Transient)?;
        values.iter().try_for_each(|value| check(value, limits, &codec))
    })
    .await
    .unwrap_or(Err(Decline::Transient))
}

/// A task's own arguments, as stored, wrapped so a bare frame converts.
pub(super) fn stored_arguments(arguments: &str) -> Value {
    let stored = if arguments.trim_start().starts_with('{') {
        serde_json::from_str(arguments).unwrap_or_else(|_| json!(arguments))
    } else {
        json!(arguments)
    };
    json!({"arguments": stored})
}

/// `503 avro_json_strict_unavailable`: a strict worker's history page or
/// completion answer cannot be projected now. The worker retries; nothing
/// binary is sent.
pub(super) fn retry_later() -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::SERVICE_UNAVAILABLE,
        response: json!({"reason": "avro_json_strict_unavailable", "detail": "projection_unavailable",
            "message": "This response cannot be sent without binary Avro now. Retry it."}),
    }
}

/// A stored strict registration that lists workflow types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Registration {
    pub(super) workflow: bool,
}

store_methods! {
    /// The strict registration `worker_id` names, if it is one.
    pub(super) async fn strict_workflow_registration(&self, worker_id: &str) -> Result<Option<Registration>> {
        let row = Self::query("SELECT capabilities,supported_workflow_types FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(None) };
        if !DB::optional_document_row(&row, "capabilities")?.as_ref().is_some_and(super::avro_json_strict::requested) {
            return Ok(None);
        }
        let types = DB::optional_document_row(&row, "supported_workflow_types")?;
        Ok(Some(Registration { workflow: types.as_ref().and_then(Value::as_array).is_some_and(|types| !types.is_empty()) }))
    }

    /// The strict bounds a claim for this registration applies, when it is
    /// a strict registration and the workflow phase is on. `Err` when it is
    /// strict and the phase is off: nothing may be claimed for it.
    pub(super) fn strict_workflow_claim(&self, capabilities: Option<&Value>) -> std::result::Result<Option<Limits>, ()> {
        if !capabilities.is_some_and(super::avro_json_strict::requested) {
            return Ok(None);
        }
        self.strict_workflow.as_ref().map(|config| Some(config.limits())).ok_or(())
    }

    /// Why `run_id`'s history through `through` cannot be sent to a strict
    /// worker, or `None` when every event converts. Only events past the
    /// run's watermark are read.
    pub(super) async fn strict_history_reason(
        &self, connection: &mut DB::Connection, run_id: &str, through: i64,
    ) -> Result<Option<Decline>> {
        let Some(config) = self.strict_workflow.as_ref() else { return Ok(None) };
        let limits = config.limits();
        let mut after = config.watermarks.checked_through(run_id, limits);
        if after >= through {
            return Ok(None);
        }
        loop {
            let (events, next) = Self::history_page_through(&mut *connection, run_id, after, CHECK_PAGE, through).await?;
            if let Err(decline) = check_all(events, limits).await {
                return Ok(Some(decline));
            }
            match next {
                Some(next) if next > after => after = next,
                _ => break,
            }
        }
        config.watermarks.record(run_id, through, limits);
        Ok(None)
    }

    /// Why a task's own `arguments` cannot be sent to a strict worker.
    pub(super) async fn strict_arguments_reason(&self, arguments: Value) -> Option<Decline> {
        let config = self.strict_workflow.as_ref()?;
        check_all(vec![arguments], config.limits()).await.err()
    }

    /// Marks a ready workflow task strict-ineligible inside a claim, and
    /// returns a sticky one to its normal queue.
    pub(super) async fn mark_strict_workflow_task(
        tx: &mut Transaction<'_, DB>, task_id: &str, payload: &Value, reason: Reason, limits: Limits,
    ) -> Result<()> {
        let mut payload = if payload.is_object() { payload.clone() } else { json!({}) };
        payload[MARK_KEY] = mark(reason, limits);
        Self::query("UPDATE workflow_tasks SET payload=$1,sticky_worker_id=NULL,sticky_until=NULL,sticky_replay_mode=NULL,
            sticky_claimed_at=NULL,updated_at=$2 WHERE id=$3")
            .bind(DB::document(&payload)).bind(DB::bind_time(super::store::now())).bind(task_id)
            .execute(&mut **tx).await?;
        Ok(())
    }

    /// Returns a strict worker's workflow-task lease to its queue: no
    /// attempt spent, no lost lease, sticky routing cleared, and the mark
    /// recorded for a deterministic decline. `false` when the lease is no
    /// longer this one; it then returns when it expires.
    pub(super) async fn release_strict_workflow_task(
        &self, task_id: &str, owner: &str, attempt: i64, decline: Decline,
    ) -> Result<bool> {
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" || DB::string(&task, "status")? != "leased"
            || DB::optional_string(&task, "lease_owner")?.as_deref() != Some(owner)
            || DB::number(&task, "attempt_count")? != attempt
        {
            tx.rollback().await?;
            return Ok(false);
        }
        let mut payload = DB::optional_document_row(&task, "payload")?.filter(Value::is_object).unwrap_or_else(|| json!({}));
        let map = payload.as_object_mut().expect("object payload");
        map.remove(super::cooperative::CLAIM_KEY);
        let poll_request_id = map.remove("_server_poll_request_id");
        if let (Decline::Deterministic(reason), Some(config)) = (decline, self.strict_workflow.as_ref()) {
            payload[MARK_KEY] = mark(reason, config.limits());
        }
        Self::query("UPDATE workflow_tasks SET status='ready',lease_owner=NULL,leased_at=NULL,lease_expires_at=NULL,
            sticky_worker_id=NULL,sticky_until=NULL,sticky_replay_mode=NULL,sticky_claimed_at=NULL,
            attempt_count=$1,payload=$2,updated_at=$3 WHERE id=$4 AND status='leased' AND lease_owner=$5")
            .bind(attempt.saturating_sub(1)).bind(DB::document(&payload)).bind(DB::bind_time(super::store::now()))
            .bind(task_id).bind(owner).execute(&mut *tx).await?;
        if let Some(id) = poll_request_id.as_ref().and_then(Value::as_str) {
            self.forget_workflow_poll(&mut tx, owner, &DB::string(&task, "queue")?, id).await?;
        }
        tx.summary_changed(&DB::string(&task, "workflow_run_id")?);
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(true)
    }

    /// Returns a strict worker's update-validation lease: pending again with
    /// no attempt spent.
    pub(super) async fn release_strict_validation(
        &self, task_id: &str, owner: &str, attempt: i64, queue: &str, poll_request_id: Option<&str>,
    ) -> Result<bool> {
        let mut tx = self.begin().await?;
        let released = DB::affected(Self::query("UPDATE workflow_update_validation_tasks SET status='pending',lease_owner=NULL,lease_expires_at=NULL,
            attempt_count=$1,updated_at=$2 WHERE id=$3 AND namespace=$4 AND status='leased' AND lease_owner=$5 AND attempt_count=$6")
            .bind(attempt.saturating_sub(1)).bind(DB::bind_time(super::store::now())).bind(task_id)
            .bind(self.namespace.as_ref()).bind(owner).bind(attempt)
            .execute(&mut *tx).await?) == 1;
        if released && let Some(id) = poll_request_id {
            self.forget_workflow_poll(&mut tx, owner, queue, id).await?;
        }
        tx.commit().await?;
        if released {
            self.wake.notify_waiters();
        }
        Ok(released)
    }

    /// The marks on ready workflow tasks of one run or one queue, as
    /// `(task_id, payload)`. Bounded, like other diagnostics.
    pub(super) async fn strict_workflow_marks(&self, run_id: Option<&str>, queue: Option<&str>) -> Result<Vec<(String, Value)>> {
        let rows = match (run_id, queue) {
            (Some(run_id), _) => Self::query("SELECT id,payload FROM workflow_tasks WHERE namespace=$1 AND workflow_run_id=$2 AND task_type='workflow' AND status='ready' LIMIT 1000")
                .bind(self.namespace.as_ref()).bind(run_id).fetch_all(&self.pool).await?,
            (None, Some(queue)) => Self::query("SELECT id,payload FROM workflow_tasks WHERE namespace=$1 AND queue=$2 AND task_type='workflow' AND status='ready' LIMIT 1000")
                .bind(self.namespace.as_ref()).bind(queue).fetch_all(&self.pool).await?,
            (None, None) => Vec::new(),
        };
        let mut marks = Vec::new();
        for row in rows {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            if payload.get(MARK_KEY).is_some() {
                marks.push((DB::string(&row, "id")?, payload));
            }
        }
        Ok(marks)
    }
}

/// Refuses a stored strict registration's workflow-side poll before any
/// claim: the workflow phase must be on and the poll must carry the
/// registration's active token.
pub(super) fn admission(enabled: bool, token: Option<&str>, authority: Option<bool>) -> Result<()> {
    if !enabled {
        return Err(super::avro_json_strict::unavailable_with_message(
            "strict_switch_off",
            "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true.",
        ));
    }
    if token.is_none() {
        return Err(RuntimeError::Protocol {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            response: json!({"reason": "avro_json_strict_registration_token_required",
                "message": "A strict worker's poll must carry its registration_token."}),
        });
    }
    if authority == Some(false) {
        return Err(refuse(StatusCode::CONFLICT, super::worker_refusals::STALE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Value as Payload;

    fn binary(codec: &ValueCodec, value: &Payload) -> Value {
        json!({"codec": "avro", "blob": codec.encode(value).unwrap()})
    }

    #[test]
    fn events_are_checked_against_the_bounds() {
        let codec = ValueCodec::new().unwrap();
        let limits = Limits::new(1 << 20, None);
        let event = json!({"sequence": 1, "payload": {"input": binary(&codec, &Payload::String("x".into()))}});
        assert_eq!(check(&event, limits, &codec), Ok(()));
        let external = json!({"payload": {"input": {"codec": "avro", "external_payload": {"uri": "s3://x"}}}});
        assert_eq!(check(&external, limits, &codec), Err(Decline::Deterministic(Reason::HistoryNotInline)));
        let not_value = json!({"payload": {"input": {"codec": "avro", "blob": "AAAA"}}});
        assert_eq!(check(&not_value, limits, &codec), Err(Decline::Deterministic(Reason::HistoryNotValue)));
        let big = json!({"payload": {"input": binary(&codec, &Payload::String("y".repeat(4096)))}});
        assert_eq!(check(&big, Limits::new(1 << 20, Some(1024)), &codec), Err(Decline::Deterministic(Reason::HistoryOverBudget)));
        assert_eq!(check(&big, Limits::new(3000, None), &codec), Err(Decline::Deterministic(Reason::HistoryOverBudget)));
        // A bare stored frame under a payload member converts.
        let bare = stored_arguments(binary(&codec, &Payload::Long(1))["blob"].as_str().unwrap());
        assert_eq!(check(&bare, limits, &codec), Ok(()));
        assert_eq!(check(&stored_arguments("{\"codec\":\"avro\",\"blob\":\"AAAA\"}"), limits, &codec),
            Err(Decline::Deterministic(Reason::HistoryNotValue)));
    }

    #[test]
    fn watermarks_start_over_when_the_bounds_change() {
        let marks = Watermarks::default();
        let limits = Limits::new(2048, None);
        assert_eq!(marks.checked_through("run", limits), 0);
        marks.record("run", 7, limits);
        assert_eq!(marks.checked_through("run", limits), 7);
        marks.record("run", 3, limits);
        assert_eq!(marks.checked_through("run", limits), 7);
        assert_eq!(marks.checked_through("run", Limits::new(4096, None)), 0);
        marks.record("run", 2, Limits::new(4096, None));
        assert_eq!(marks.checked_through("run", Limits::new(4096, None)), 2);
        assert_eq!(marks.checked_through("run", limits), 0);
    }

    /// The store's own refusal: with the workflow phase off, nothing is
    /// claimed for a stored strict registration, whichever route reaches the
    /// claim. HTTP admission refuses such a poll first; this is the layer
    /// behind it. With the phase on, the same row is claimed.
    #[tokio::test]
    async fn nothing_is_claimed_for_a_strict_registration_with_the_phase_off() {
        use super::super::store::Store;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("strict-claim.sqlite");
        let off = Store::<sqlx::Sqlite>::new(super::super::sqlite::open(path.to_str().unwrap()).await.unwrap());
        off.register(json!({"worker_id":"strict","task_queue":"strict","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[],
            "capabilities":[super::super::avro_json_strict::CAPABILITY, egress::CAPABILITY]}),
            &super::super::QueryTaskConfig::default()).await.unwrap();
        let input = json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()});
        off.start(json!({"workflow_id":"strict-run","workflow_type":"echo","task_queue":"strict","input":input}),
            Default::default(), None, None).await.unwrap();
        let poll = json!({"worker_id":"strict","task_queue":"strict","timeout_seconds":0});
        let answer = off.poll(poll.clone(), "workflow", "1.20").await.unwrap();
        assert!(answer["task"].is_null(), "{answer}");
        let task: (String, i64, Option<String>) = sqlx::query_as(
            "SELECT status,attempt_count,lease_owner FROM workflow_tasks WHERE task_type='workflow'")
            .fetch_one(&off.pool).await.unwrap();
        assert_eq!(task, ("ready".to_owned(), 0, None));
        let on = off.with_strict_workflow(Some(Config::new(None, Declines::default())));
        let answer = on.poll(poll, "workflow", "1.20").await.unwrap();
        assert_eq!(answer["task"]["workflow_id"], "strict-run", "{answer}");
        assert_eq!(answer["task"]["workflow_task_attempt"], 1, "{answer}");
        off.close().await;
    }

    #[test]
    fn projection_failures_map_to_declines() {
        assert_eq!(decline(egress::Reason::Authority), Decline::Transient);
        assert_eq!(decline(egress::Reason::Unavailable), Decline::Transient);
        assert_eq!(decline(egress::Reason::NotInline), Decline::Deterministic(Reason::HistoryNotInline));
        assert_eq!(decline(egress::Reason::NotValue), Decline::Deterministic(Reason::HistoryNotValue));
        assert_eq!(decline(egress::Reason::PayloadOverBudget), Decline::Deterministic(Reason::HistoryOverBudget));
        assert_eq!(decline(egress::Reason::ResponseOverBudget), Decline::Deterministic(Reason::ResponseOverBudget));
    }
}
