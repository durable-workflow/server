//! Strict Avro JSON activity workers (Server #1598). A registration that
//! carries `avro_json_strict_v1` is never sent binary Avro: each activity
//! poll returns Avro JSON arguments or nothing. A transient projection failure
//! releases the provisional delivery back to its queue. A deterministic one
//! also marks the task, so later strict polls skip it before claiming while
//! binary-capable workers still claim it. Strict mode never fails user work.
//! See `docs/contracts/avro-json-strict-mode.md`.

use super::{
    Result, RuntimeError,
    worker_poll_fence::WorkerPollFence,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, Mutex},
};

/// The flat registration capability that asks for strict mode.
pub(super) const CAPABILITY: &str = "avro_json_strict_v1";
/// The task payload member that marks a task strict-ineligible.
pub(super) const MARK_KEY: &str = "_native_avro_json_strict";
const METRIC: &str = "dw_avro_json_strict_declines_total";

/// The argument bounds a strict decision is measured against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Limits {
    /// The inline binary and envelope bound: the payload ceiling, lowered by
    /// any structural payload limit.
    pub(super) inline_bytes: usize,
    /// The ordinary payload ceiling, which also bounds the whole response.
    pub(super) payload_bytes: usize,
}

impl Limits {
    pub(super) fn new(payload_bytes: usize, structural: Option<usize>) -> Self {
        Self { inline_bytes: structural.map_or(payload_bytes, |limit| limit.min(payload_bytes)), payload_bytes }
    }
}

/// What a poll may do beyond the ordinary claim. A strict registration is
/// claimed only under `strict`; any other claim path refuses it.
#[derive(Clone, Copy, Default)]
pub(super) struct PollGrants<'a> {
    pub(super) trace_registration: Option<&'a str>,
    pub(super) strict: Option<Limits>,
}

impl<'a> PollGrants<'a> {
    pub(super) fn trace(trace_registration: Option<&'a str>) -> Self {
        Self { trace_registration, strict: None }
    }
}

/// Why a deterministic decline will not change on retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    /// An external reference or any other envelope that is not inline binary.
    NotInline,
    /// Not one complete inline Value within the depth and count bounds.
    NotValue,
    /// The binary, the Avro JSON envelope or the response exceeds its bound
    /// for every worker: raise `DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` or
    /// `DW_MAX_PAYLOAD_BYTES`.
    ArgumentsOverBudget,
    /// The response fits `DW_MAX_PAYLOAD_BYTES` but not the room left after
    /// the worker's capability-digest headers, or (workflow phase) the first
    /// response cannot fit even when shortened to one history event.
    ResponseOverBudget,
    /// Workflow phase: a history payload is an external payload reference or
    /// another non-inline envelope.
    HistoryNotInline,
    /// Workflow phase: a history payload is not one complete inline Value.
    HistoryNotValue,
    /// Workflow phase: a history payload's binary or Avro JSON envelope
    /// exceeds the inline bound, or one converted event exceeds
    /// `DW_MAX_PAYLOAD_BYTES`.
    HistoryOverBudget,
}

impl Reason {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::NotInline => "arguments_not_inline",
            Self::NotValue => "arguments_not_value",
            Self::ArgumentsOverBudget => "arguments_over_budget",
            Self::ResponseOverBudget => "response_over_budget",
            Self::HistoryNotInline => "history_not_inline",
            Self::HistoryNotValue => "history_not_value",
            Self::HistoryOverBudget => "history_over_budget",
        }
    }

    /// A budget reason lapses once either bound grows.
    const fn budget(self) -> bool {
        matches!(self, Self::ArgumentsOverBudget | Self::ResponseOverBudget | Self::HistoryOverBudget)
    }
}

/// Why a strict poll delivered nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decline {
    /// A later poll may succeed: the task returns to its queue unmarked.
    Transient,
    /// The task is marked and never offered to a strict worker again.
    Deterministic(Reason),
}

impl Decline {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Deterministic(reason) => reason.label(),
        }
    }
}

/// Whether a registration's capability flags ask for strict mode.
pub(super) fn requested(flags: &Value) -> bool {
    flags.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == CAPABILITY))
}

/// The mark a deterministic decline records on its task. Version 2 says that
/// the task has arguments: before it, one without any was marked as well.
pub(super) fn mark(reason: Reason, limits: Limits) -> Value {
    json!({"version": 2, "reason": reason.label(), "inline_bytes": limits.inline_bytes, "payload_bytes": limits.payload_bytes})
}

/// Whether a strict claim skips this task. A budget mark lapses once either
/// bound is larger than the one it was measured against, so the task is
/// offered again (and marked again if it still does not fit).
pub(super) fn skips(payload: &Value, current: Limits) -> bool {
    let Some(mark) = payload.get(MARK_KEY).filter(|mark| mark.is_object()) else {
        return false;
    };
    let budget = [Reason::ArgumentsOverBudget, Reason::ResponseOverBudget, Reason::HistoryOverBudget]
        .iter().any(|reason| reason.budget() && mark["reason"] == reason.label());
    if !budget {
        return mark["reason"] != Reason::NotInline.label() || mark["version"] == 2;
    }
    let within = |field: &str, current: usize| {
        mark[field].as_u64().is_none_or(|recorded| u64::try_from(current).is_ok_and(|current| current <= recorded))
    };
    within("inline_bytes", current.inline_bytes) && within("payload_bytes", current.payload_bytes)
}

/// The describe view of a task's mark, while it still applies.
pub(super) fn view(payload: &Value, current: Limits) -> Option<Value> {
    skips(payload, current).then(|| json!({"eligible": false, "reason": payload[MARK_KEY]["reason"]}))
}

/// `409 avro_json_strict_unavailable`, naming the unmet condition.
pub(super) fn unavailable_with_message(detail: &'static str, message: &'static str) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::CONFLICT,
        response: json!({"reason": "avro_json_strict_unavailable", "detail": detail,
            "message": message}),
    }
}

fn route_unsupported() -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::CONFLICT,
        response: json!({"reason": "avro_json_strict_route_unsupported",
            "message": "This route can deliver binary Avro, so a strict worker cannot use it."}),
    }
}

/// Which strict phases this server serves: the activity phase
/// (`DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED`) and the workflow phase
/// (`DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Phases {
    pub(super) activity: bool,
    pub(super) workflow: bool,
}

/// Whether a registration body lists workflow types: a workflow-phase
/// registration.
pub(super) fn lists_workflow_types(body: &Value) -> bool {
    body["supported_workflow_types"].as_array().is_some_and(|types| !types.is_empty())
}

/// Whether a registration body needs the activity phase: it lists activity
/// types, or it lists no workflow types (a phase 1 registration).
fn needs_activity_phase(body: &Value) -> bool {
    !lists_workflow_types(body) || body["supported_activity_types"].as_array().is_some_and(|types| !types.is_empty())
}

/// The registration refusal for a strict request, if any. Checked before
/// anything is written.
pub(super) fn registration_refusal(phases: Phases, anonymous: bool, body: &Value, manifest: &Value) -> Option<RuntimeError> {
    let has = |flag: &str| body["capabilities"].as_array().is_some_and(|flags| flags.iter().any(|value| value == flag));
    // Either version of a projection serves a strict worker (Server #1794).
    let flags = body["capabilities"].as_array();
    let projects_arguments = flags.is_some_and(|flags| flags.iter().any(super::avro_json_egress::is_flag));
    let projects_workflow_tasks = flags.is_some_and(|flags| flags.iter().any(super::avro_json_workflow_egress::is_flag));
    let workflows = lists_workflow_types(body);
    let activities = needs_activity_phase(body);
    let (detail, message) = if !phases.activity && !phases.workflow {
        let message = match (workflows, activities) {
            (true, true) => "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true and DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true.",
            (true, false) => "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true.",
            (false, _) => "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true.",
        };
        ("strict_switch_off", message)
    } else if anonymous {
        ("identity_required", "This server cannot serve this worker without binary Avro.")
    } else if workflows && !phases.workflow {
        (
            "workflow_phase_reserved",
            "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true.",
        )
    } else if activities && !phases.activity {
        (
            "strict_switch_off",
            "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true.",
        )
    } else if activities && (!projects_arguments || !has(super::activity_deliveries::CAPABILITY)) {
        ("missing_capability", "This server cannot serve this worker without binary Avro.")
    } else if workflows && !projects_workflow_tasks {
        ("missing_capability", "This server cannot serve this worker without binary Avro.")
    } else if manifest["worker_sessions"]["supported"] == true {
        ("worker_sessions_unsupported", "This server cannot serve this worker without binary Avro.")
    } else {
        return None;
    };
    Some(unavailable_with_message(detail, message))
}

/// The registration reply's confirmation of strict mode. It names the
/// capability it accepts, because the reply's `capabilities` list echoes the
/// stored flags on every server, including one that does not know strict
/// mode: only this member is a confirmation. With the workflow phase on it
/// is version 2: `phase` is the phase this registration is served under and
/// `phases` lists every phase this server serves.
pub(super) fn confirmation(phases: Phases, body: &Value) -> Value {
    if !phases.workflow {
        return json!({"capability": CAPABILITY, "version": 1, "phase": "activity"});
    }
    let served: Vec<&str> = [("activity", phases.activity), ("workflow", true)].into_iter()
        .filter_map(|(phase, on)| on.then_some(phase)).collect();
    let phase = if lists_workflow_types(body) { "workflow" } else { "activity" };
    json!({"capability": CAPABILITY, "version": 2, "phase": phase, "phases": served})
}

/// A poll admitted under a strict registration: the switch must be on and
/// the poll must carry the registration's active incarnation token. Checked
/// before any replay or claim.
pub(super) fn admit_poll(fence: &WorkerPollFence, body: &Value, strict: Option<Limits>) -> Result<()> {
    if !fence.has_capability(CAPABILITY) {
        return Ok(());
    }
    if strict.is_none() {
        return Err(unavailable_with_message(
            "strict_switch_off",
            "This server cannot serve this worker without binary Avro; set DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true.",
        ));
    }
    let Some(token) = super::avro_json_egress::registration_token(body) else {
        return Err(RuntimeError::Protocol {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            response: json!({"reason": "avro_json_strict_registration_token_required",
                "message": "A strict worker's poll must carry its registration_token."}),
        });
    };
    if !fence.owns_incarnation(token) {
        return Err(super::refuse(StatusCode::CONFLICT, super::worker_refusals::STALE));
    }
    Ok(())
}

/// The claim's check of the registration it claims for: a strict
/// registration is claimed only by a strict poll.
pub(super) fn claim_registration(flags: Option<&Value>, strict: Option<Limits>) -> Result<Option<Limits>> {
    if !flags.is_some_and(requested) {
        return Ok(None);
    }
    strict.map(Some).ok_or_else(route_unsupported)
}

/// Process-local decline counters for `GET /metrics`.
#[derive(Clone, Default)]
pub(super) struct Declines(Arc<Mutex<BTreeMap<&'static str, u64>>>);

impl Declines {
    pub(super) fn record(&self, decline: Decline) {
        let mut counts = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let count = counts.entry(decline.label()).or_default();
        *count = count.saturating_add(1);
    }

    pub(super) fn append_exposition(&self, out: &mut String) {
        let counts = self.0.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let _ = writeln!(out, "# HELP {METRIC} Tasks a strict Avro JSON worker was not sent, by reason.");
        let _ = writeln!(out, "# TYPE {METRIC} counter");
        for decline in [
            Decline::Transient,
            Decline::Deterministic(Reason::NotInline),
            Decline::Deterministic(Reason::NotValue),
            Decline::Deterministic(Reason::ArgumentsOverBudget),
            Decline::Deterministic(Reason::ResponseOverBudget),
            Decline::Deterministic(Reason::HistoryNotInline),
            Decline::Deterministic(Reason::HistoryNotValue),
            Decline::Deterministic(Reason::HistoryOverBudget),
        ] {
            let label = decline.label();
            let _ = writeln!(out, "{METRIC}{{reason=\"{label}\"}} {}", counts.get(label).copied().unwrap_or(0));
        }
    }
}

store_methods! {
    /// Whether a worker's registration asks for strict mode. Read before
    /// the poll: a registration replaced in between either fails poll
    /// admission or fails the projection's authority read, so an answer is
    /// never sent binary on the strength of a stale read.
    pub(super) async fn strict_registration(&self, worker_id: &str) -> Result<bool> {
        let row = Self::query("SELECT capabilities FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&self.pool).await?;
        Ok(match row {
            Some(row) => DB::optional_document_row(&row, "capabilities")?.as_ref().is_some_and(requested),
            None => false,
        })
    }

    /// The marks on ready activity tasks of one run or one queue, as
    /// `(activity_execution_id, payload)`. Bounded, like other diagnostics.
    pub(super) async fn strict_marks(&self, run_id: Option<&str>, queue: Option<&str>) -> Result<Vec<(String, Value)>> {
        let rows = match (run_id, queue) {
            (Some(run_id), _) => Self::query("SELECT payload FROM workflow_tasks WHERE namespace=$1 AND workflow_run_id=$2 AND task_type='activity' AND status='ready' LIMIT 1000")
                .bind(self.namespace.as_ref()).bind(run_id).fetch_all(&self.pool).await?,
            (None, Some(queue)) => Self::query("SELECT payload FROM workflow_tasks WHERE namespace=$1 AND queue=$2 AND task_type='activity' AND status='ready' LIMIT 1000")
                .bind(self.namespace.as_ref()).bind(queue).fetch_all(&self.pool).await?,
            (None, None) => Vec::new(),
        };
        let mut marks = Vec::new();
        for row in rows {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            if payload.get(MARK_KEY).is_some()
                && let Some(activity) = payload["activity_execution_id"].as_str()
            {
                marks.push((activity.to_owned(), payload));
            }
        }
        Ok(marks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_marks_lapse_when_either_bound_grows() {
        let limits = Limits::new(2048, Some(1024));
        assert_eq!(limits, Limits { inline_bytes: 1024, payload_bytes: 2048 });
        let payload = json!({MARK_KEY: mark(Reason::ArgumentsOverBudget, limits)});
        assert!(skips(&payload, limits));
        assert!(skips(&payload, Limits::new(1024, None)));
        assert!(!skips(&payload, Limits::new(4096, Some(1024))));
        assert!(!skips(&payload, Limits::new(2048, Some(2048))));
        assert!(!skips(&payload, Limits::new(4096, Some(2048))));
        for reason in [Reason::NotInline, Reason::NotValue, Reason::HistoryNotInline, Reason::HistoryNotValue] {
            assert!(skips(&json!({MARK_KEY: mark(reason, limits)}), Limits::new(1 << 30, None)));
        }
        let response = json!({MARK_KEY: mark(Reason::ResponseOverBudget, limits)});
        assert!(skips(&response, limits));
        assert!(!skips(&response, Limits::new(4096, Some(1024))));
        assert!(!skips(&json!({}), limits));
        let history = json!({MARK_KEY: mark(Reason::HistoryOverBudget, limits)});
        assert!(skips(&history, limits));
        assert!(!skips(&history, Limits::new(4096, Some(1024))));
        assert_eq!(view(&payload, limits), Some(json!({"eligible": false, "reason": "arguments_over_budget"})));
    }

    #[test]
    fn registration_names_the_first_unmet_condition() {
        let activity = Phases { activity: true, workflow: false };
        let both = Phases { activity: true, workflow: true };
        let workflow_only = Phases { activity: false, workflow: true };
        let off = Phases::default();
        let flags = json!([super::super::avro_json_egress::CAPABILITY, super::super::activity_deliveries::CAPABILITY, CAPABILITY]);
        let ok = json!({"capabilities": flags, "supported_workflow_types": []});
        let detail = |error: Option<RuntimeError>| match error {
            Some(RuntimeError::Protocol { response, .. }) => response["detail"].as_str().map(str::to_owned),
            _ => None,
        };
        assert_eq!(detail(registration_refusal(activity, false, &ok, &json!({}))), None);
        assert_eq!(detail(registration_refusal(off, false, &ok, &json!({}))).as_deref(), Some("strict_switch_off"));
        assert_eq!(detail(registration_refusal(activity, true, &ok, &json!({}))).as_deref(), Some("identity_required"));
        let workflows = json!({"capabilities": flags, "supported_workflow_types": ["echo"]});
        assert_eq!(detail(registration_refusal(activity, false, &workflows, &json!({}))).as_deref(), Some("workflow_phase_reserved"));
        let missing = json!({"capabilities": [CAPABILITY], "supported_workflow_types": []});
        assert_eq!(detail(registration_refusal(activity, false, &missing, &json!({}))).as_deref(), Some("missing_capability"));
        let sessions = json!({"worker_sessions": {"supported": true}});
        assert_eq!(detail(registration_refusal(activity, false, &ok, &sessions)).as_deref(), Some("worker_sessions_unsupported"));

        // The workflow phase: the workflow-task response flag, and the
        // activity phase only for a registration that also lists activities.
        let workflow_flags = json!([super::super::avro_json_workflow_egress::CAPABILITY, CAPABILITY]);
        let strict_workflow = json!({"capabilities": workflow_flags, "supported_workflow_types": ["echo"]});
        assert_eq!(detail(registration_refusal(workflow_only, false, &strict_workflow, &json!({}))), None);
        assert_eq!(detail(registration_refusal(both, false, &strict_workflow, &json!({}))), None);
        assert_eq!(detail(registration_refusal(workflow_only, false, &ok, &json!({}))).as_deref(), Some("strict_switch_off"));
        let without_flag = json!({"capabilities": [CAPABILITY], "supported_workflow_types": ["echo"]});
        assert_eq!(detail(registration_refusal(both, false, &without_flag, &json!({}))).as_deref(), Some("missing_capability"));
        let mixed = json!({"capabilities": workflow_flags, "supported_workflow_types": ["echo"], "supported_activity_types": ["act"]});
        assert_eq!(detail(registration_refusal(workflow_only, false, &mixed, &json!({}))).as_deref(), Some("strict_switch_off"));
        assert_eq!(detail(registration_refusal(both, false, &mixed, &json!({}))).as_deref(), Some("missing_capability"));
        let mixed_flags = json!([super::super::avro_json_workflow_egress::CAPABILITY, super::super::avro_json_egress::CAPABILITY,
            super::super::activity_deliveries::CAPABILITY, CAPABILITY]);
        let mixed = json!({"capabilities": mixed_flags, "supported_workflow_types": ["echo"], "supported_activity_types": ["act"]});
        assert_eq!(detail(registration_refusal(both, false, &mixed, &json!({}))), None);
    }

    #[test]
    fn confirmation_names_the_phases_this_server_serves() {
        let workflows = json!({"supported_workflow_types": ["echo"]});
        let activities = json!({"supported_workflow_types": []});
        assert_eq!(confirmation(Phases { activity: true, workflow: false }, &activities),
            json!({"capability": CAPABILITY, "version": 1, "phase": "activity"}));
        assert_eq!(confirmation(Phases { activity: true, workflow: true }, &workflows),
            json!({"capability": CAPABILITY, "version": 2, "phase": "workflow", "phases": ["activity", "workflow"]}));
        assert_eq!(confirmation(Phases { activity: true, workflow: true }, &activities),
            json!({"capability": CAPABILITY, "version": 2, "phase": "activity", "phases": ["activity", "workflow"]}));
        assert_eq!(confirmation(Phases { activity: false, workflow: true }, &workflows),
            json!({"capability": CAPABILITY, "version": 2, "phase": "workflow", "phases": ["workflow"]}));
    }

    #[test]
    fn only_a_strict_poll_claims_for_a_strict_registration() {
        let limits = Limits::new(2048, None);
        let strict = json!([CAPABILITY]);
        assert!(matches!(claim_registration(Some(&strict), None),
            Err(RuntimeError::Protocol { response, .. }) if response["reason"] == "avro_json_strict_route_unsupported"));
        assert_eq!(claim_registration(Some(&strict), Some(limits)).ok(), Some(Some(limits)));
        assert_eq!(claim_registration(Some(&json!(["query_tasks"])), Some(limits)).ok(), Some(None));
        assert_eq!(claim_registration(None, None).ok(), Some(None));
    }

    #[test]
    fn declines_are_counted_by_reason() {
        let declines = Declines::default();
        declines.record(Decline::Transient);
        declines.record(Decline::Deterministic(Reason::ArgumentsOverBudget));
        declines.record(Decline::Deterministic(Reason::ArgumentsOverBudget));
        let mut text = String::new();
        declines.append_exposition(&mut text);
        assert!(text.contains("dw_avro_json_strict_declines_total{reason=\"transient\"} 1\n"), "{text}");
        assert!(text.contains("dw_avro_json_strict_declines_total{reason=\"arguments_over_budget\"} 2\n"), "{text}");
        assert!(text.contains("dw_avro_json_strict_declines_total{reason=\"arguments_not_value\"} 0\n"), "{text}");
        assert!(text.contains("dw_avro_json_strict_declines_total{reason=\"response_over_budget\"} 0\n"), "{text}");
    }
}
