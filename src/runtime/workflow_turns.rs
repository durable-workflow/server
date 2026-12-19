use std::collections::BTreeSet;

use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

use super::{Result, backend::Backend, refuse, store::Store, transaction::Transaction};

pub(super) const ENROLLMENT: &str = "_server_workflow_turn_enrollment";
pub(super) const CLAIM_ORDINAL: &str = "_server_workflow_turn_ordinal";
pub(super) const CLAIM_SNAPSHOT: &str = "_server_workflow_turn_history_snapshot";
pub(super) const CLAIM_CURSOR_KEY: &str = "_server_workflow_turn_history_cursor_key";
pub(super) const CLAIM_GROUP_AUTHORING: &str = "_server_grouped_turn_input_authoring";
const GROUP_WAKE_INPUTS: &str = "_server_workflow_group_wake_inputs";
pub(super) const CHILD_RESUME_EVENT: &str = "child_resume_event_id";
pub(super) const CAPABILITY: &str = "workflow_task_turns";
pub(super) const CHILD_INPUT_CAPABILITY: &str = "plain_child_turn_inputs";
pub(super) const GROUP_INPUT_CAPABILITY: &str = "grouped_workflow_turn_inputs";
pub(super) const GROUP_INPUT_AUTHORING: &str = "grouped_workflow_turn_inputs_required";
/// Server #1906: a service call's or external signal's outcome is the
/// recorded input of the turn it resumes, for readers that negotiate it.
pub(super) const OUTCOME_INPUT_CAPABILITY: &str = "command_outcome_turn_inputs";
/// Set on a claim whose worker negotiated `OUTCOME_INPUT_CAPABILITY`, for a
/// task resumed by one of those outcomes.
pub(super) const CLAIM_OUTCOME_AUTHORING: &str = "_server_command_outcome_turn_input_authoring";
/// The outcome event that resolves the resuming command, and the turn after
/// the one that recorded it or the first turn after it was delivered.
const OUTCOME_EVENT_SQL: &str = "SELECT e.id,e.sequence,e.payload,i.turn_sequence FROM dw_workflow_turns t
    JOIN dw_workflow_turns p ON p.workflow_run_id=t.workflow_run_id AND p.turn_sequence=t.turn_sequence-1
    JOIN workflow_history_events e ON e.workflow_run_id=t.workflow_run_id AND e.sequence>p.history_start_sequence AND e.sequence<=t.history_start_sequence
    LEFT JOIN dw_workflow_turn_inputs i ON i.workflow_run_id=e.workflow_run_id AND i.history_sequence=e.sequence
    WHERE t.workflow_run_id=$1 AND t.turn_sequence=$2 AND e.event_type=$3 ORDER BY e.sequence";
/// Whether a reader of the run's history through the cutoff must read
/// command outcome inputs.
pub(super) const OUTCOME_TURN_INPUT_SQL: &str = "SELECT i.history_sequence FROM dw_workflow_turn_inputs i
    JOIN workflow_history_events e ON e.workflow_run_id=i.workflow_run_id AND e.sequence=i.history_sequence
    JOIN dw_workflow_turns t ON t.workflow_run_id=i.workflow_run_id AND t.turn_sequence=i.turn_sequence
    WHERE i.workflow_run_id=$1 AND i.history_sequence<=$2 AND t.history_start_sequence<=$3
    AND e.event_type IN ('ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','ExternalSignalDelivered','ExternalSignalFailed')
    LIMIT 1";
/// The staged patch markers a reader through a cutoff must understand.
pub(super) const STAGED_PATCH_MARKERS_SQL: &str = "SELECT change_id,version FROM dw_staged_workflow_patch_markers
            WHERE workflow_run_id=$1 AND history_sequence<=$2";
/// The open turn's frozen patch decisions.
pub(super) const OPEN_TURN_PATCH_STATES_SQL: &str = "SELECT staged_patch_states FROM dw_workflow_turns WHERE workflow_run_id=$1 AND open_guard=1";
pub(super) const PATCH_CAPABILITY: &str = "staged_workflow_patches";
pub(super) const UNSUPPORTED_PATCH: &str = "unsupported_workflow_patch";
const PATCH_CLAIM_INCARNATION: &str = "_server_staged_patch_claim_incarnation";
const PATCH_REFUSALS: &str = "_server_staged_patch_refusals";
pub(super) const PROTOCOL_MINOR: u8 = 24;
pub(super) const PROTOCOL_VERSION: &str = "1.24";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Disabled,
    Replay,
    #[cfg(debug_assertions)]
    Fixture,
    #[cfg(debug_assertions)]
    Negotiated,
    #[cfg(debug_assertions)]
    GroupedInputFixture,
    #[cfg(debug_assertions)]
    ChildInputFixture,
    #[cfg(debug_assertions)]
    SdkBehaviorFlagsFixture { authoring: bool },
    Rolling { group_input_authoring: bool },
}

#[derive(Clone, Copy, Default)]
pub(super) enum Enrollment {
    #[default]
    Disabled,
    #[cfg(debug_assertions)]
    Always,
    #[cfg(debug_assertions)]
    GroupedInputFixture,
    #[cfg(debug_assertions)]
    ChildInputFixture,
    ReadyCohort { stale_after: i64 },
}

impl Mode {
    pub(super) fn records(self) -> bool {
        self != Self::Disabled
    }

    pub(super) fn negotiates(self) -> bool {
        match self {
            Self::Replay | Self::Rolling { .. } => true,
            #[cfg(debug_assertions)]
            Self::Negotiated | Self::ChildInputFixture | Self::GroupedInputFixture | Self::SdkBehaviorFlagsFixture { .. } => true,
            _ => false,
        }
    }

    pub(super) fn manages_staged_patches(self) -> bool {
        match self {
            Self::Rolling { .. } => true,
            #[cfg(debug_assertions)]
            Self::Negotiated | Self::GroupedInputFixture => true,
            _ => false,
        }
    }

    pub(super) fn group_input_authoring(self) -> bool {
        matches!(self, Self::Rolling { group_input_authoring: true })
    }

    pub(super) fn accepts_unmarked_group_input_imports(self) -> bool {
        match self {
            #[cfg(debug_assertions)]
            Self::GroupedInputFixture => true,
            _ => false,
        }
    }

    pub(super) fn accepts_group_input_requirements(self) -> bool {
        matches!(self, Self::Replay | Self::Rolling { .. }) || self.accepts_unmarked_group_input_imports()
    }

    pub(super) fn reads_sdk_behavior_flags(self) -> bool {
        match self {
            Self::Replay | Self::Rolling { .. } => true,
            #[cfg(debug_assertions)]
            Self::SdkBehaviorFlagsFixture { .. } => true,
            _ => false,
        }
    }

    /// Server #1784: every release mode that reads flags also accepts a
    /// proposal, but only from an acknowledged reader registration (the
    /// completion guard enforces that). The debug fixture keeps a
    /// replay-only variant so tests can still prove a disabled author.
    pub(super) fn sdk_behavior_flag_authoring(self) -> bool {
        match self {
            Self::Replay | Self::Rolling { .. } => true,
            #[cfg(debug_assertions)]
            Self::SdkBehaviorFlagsFixture { authoring } => authoring,
            _ => false,
        }
    }

    pub(super) fn records_child_inputs(self) -> bool {
        match self {
            #[cfg(debug_assertions)]
            Self::ChildInputFixture => true,
            _ => false,
        }
    }

    pub(super) fn enrollment(self, stale_after: i64) -> Enrollment {
        match self {
            Self::Disabled | Self::Replay => Enrollment::Disabled,
            #[cfg(debug_assertions)]
            Self::Fixture | Self::Negotiated | Self::SdkBehaviorFlagsFixture { .. } => Enrollment::Always,
            #[cfg(debug_assertions)]
            Self::GroupedInputFixture => Enrollment::GroupedInputFixture,
            #[cfg(debug_assertions)]
            Self::ChildInputFixture => Enrollment::ChildInputFixture,
            Self::Rolling { .. } => Enrollment::ReadyCohort { stale_after },
        }
    }
}

impl Enrollment {
    pub(super) fn records_group_wakes(self) -> bool {
        match self {
            #[cfg(debug_assertions)]
            Self::GroupedInputFixture => true,
            _ => false,
        }
    }

    pub(super) fn records_child_inputs(self) -> bool {
        match self {
            #[cfg(debug_assertions)]
            Self::ChildInputFixture => true,
            _ => false,
        }
    }
}

pub(super) fn child_terminal_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "ChildRunCompleted" => Some("ChildRunCompleted"),
        "ChildRunFailed" => Some("ChildRunFailed"),
        "ChildRunCancelled" => Some("ChildRunCancelled"),
        "ChildRunTerminated" => Some("ChildRunTerminated"),
        _ => None,
    }
}

pub(super) fn child_result_in_turn_gap(sequence: i64, previous_end: Option<i64>, start: i64) -> bool {
    previous_end.is_some_and(|end| end < sequence) && sequence <= start
}

pub(super) fn plain_child_resume_matches(task: &Value, kind: &str, event: &Value) -> bool {
    task["workflow_wait_kind"] == "child"
        && task["resume_source_kind"] == "child_workflow_run"
        && task["workflow_event_type"] == kind
        && event.get("parallel_group_id").is_none()
        && task["child_call_id"].as_str().is_some_and(|id| !id.is_empty() && event["child_call_id"] == id)
        && task["child_workflow_run_id"].as_str().is_some_and(|id| !id.is_empty()
            && task["resume_source_id"] == id && event["child_workflow_run_id"] == id)
        && task["workflow_sequence"].as_i64().is_some_and(|sequence| sequence > 0 && event["sequence"] == sequence)
}

/// The outcome event a `service_call` or `external_signal` resume names,
/// when it is one that resolves the command.
pub(super) fn command_outcome_kind(resume: &str, kind: &str) -> Option<&'static str> {
    match (resume, kind) {
        ("service_call", "ServiceCallStarted") => Some("ServiceCallStarted"),
        ("service_call", "ServiceCallCompleted") => Some("ServiceCallCompleted"),
        ("service_call", "ServiceCallFailed") => Some("ServiceCallFailed"),
        ("service_call", "ServiceCallCancelled") => Some("ServiceCallCancelled"),
        ("external_signal", "ExternalSignalDelivered") => Some("ExternalSignalDelivered"),
        ("external_signal", "ExternalSignalFailed") => Some("ExternalSignalFailed"),
        _ => None,
    }
}

/// Whether a history event is a command outcome that can be a turn input.
pub(super) fn is_command_outcome(kind: &str) -> bool {
    ["service_call", "external_signal"].iter().any(|resume| command_outcome_kind(resume, kind).is_some())
}

/// Whether a workflow task is resumed by a command outcome. Only these
/// tasks author an outcome input.
pub(super) fn resumes_on_command_outcome(task: &Value) -> bool {
    matches!(task["resume_source_kind"].as_str(), Some("service_call" | "external_signal"))
}

/// The task's own outcome event names its command's sequence and, for a
/// service call, the call, or for an external signal, the delivery key.
fn command_outcome_matches(task: &Value, event: &Value) -> bool {
    let (field, id) = match task["resume_source_kind"].as_str() {
        Some("service_call") => ("service_call_id", &task["service_call_id"]),
        Some("external_signal") => ("request_id", &task["resume_source_id"]),
        _ => return false,
    };
    task["workflow_sequence"].as_i64().is_some_and(|sequence| sequence > 0 && event["sequence"] == sequence)
        && id.as_str().is_some_and(|id| !id.is_empty() && event[field] == id)
}

pub(super) fn supported(manifest: &Value) -> bool {
    supports(manifest, CAPABILITY)
}

pub(super) fn outcome_inputs_supported(manifest: &Value) -> bool {
    supported(manifest) && supports(manifest, OUTCOME_INPUT_CAPABILITY)
}

pub(super) fn child_inputs_supported(manifest: &Value) -> bool {
    supported(manifest) && supports(manifest, CHILD_INPUT_CAPABILITY)
}

pub(super) fn group_inputs_supported(manifest: &Value) -> bool {
    supported(manifest) && supports(manifest, GROUP_INPUT_CAPABILITY)
}

pub(super) fn supports(manifest: &Value, capability: &str) -> bool {
    manifest[capability]["supported"] == true
        && manifest[capability]["minimum_protocol_version"] == PROTOCOL_VERSION
}

pub(super) fn descriptor() -> Value {
    json!({"supported":true,"minimum_protocol_version":PROTOCOL_VERSION})
}

pub(super) fn patch_registration(raw: &Value) -> Result<Option<Value>> {
    if !supports(&raw["capability_manifest"], PATCH_CAPABILITY) {
        return Ok(None);
    }
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_supported_patch_ids");
    let ids = raw["supported_patch_ids"].as_array().ok_or_else(invalid)?;
    let mut distinct = BTreeSet::new();
    for id in ids {
        let id = id.as_str().ok_or_else(invalid)?;
        if id.is_empty() || trim_change_id(id) != id || !distinct.insert(id) {
            return Err(invalid());
        }
    }
    let mut registration = descriptor();
    registration["supported_patch_ids"] = json!(ids);
    Ok(Some(registration))
}

pub(super) fn trim_change_id(id: &str) -> &str {
    id.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\0' | '\x0b'))
}

fn patch_support(manifest: &Value) -> Option<&[Value]> {
    supports(manifest, PATCH_CAPABILITY)
        .then(|| manifest[PATCH_CAPABILITY]["supported_patch_ids"].as_array())
        .flatten()
        .map(Vec::as_slice)
}

pub(super) fn staged_patches_supported(manifest: &Value) -> bool {
    supported(manifest) && patch_support(manifest).is_some()
}

pub(super) fn staged_patch_declared(manifest: &Value, change_id: &str) -> bool {
    supported(manifest) && patch_support(manifest)
        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(change_id)))
}

pub(super) fn unsupported_patch_report(body: &Value) -> Result<(&str, i64, &str)> {
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_staged_workflow_patch_release");
    let failure = &body["failure"];
    let change_id = failure["change_id"].as_str()
        .filter(|id| !id.is_empty() && trim_change_id(id) == *id).ok_or_else(invalid)?;
    let version = failure["recorded_version"].as_i64()
        .filter(|version| matches!(version, -1 | 1)).ok_or_else(invalid)?;
    let token = body["registration_token"].as_str()
        .filter(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .ok_or_else(invalid)?;
    Ok((change_id, version, token))
}

fn incarnation_digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

pub(super) enum Claim {
    Legacy,
    Open(OpenTurn),
    OtherWriter,
}

#[derive(Serialize)]
pub(super) struct OpenTurn {
    pub(super) turn_sequence: i64,
    pub(super) history_start_sequence: i64,
    pub(super) history_end_sequence: Option<i64>,
    #[serde(skip)]
    patch_states: Option<Value>,
}

#[derive(Serialize)]
pub(super) struct InputApplication {
    pub(super) history_sequence: i64,
    pub(super) turn_sequence: i64,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(super) enum GroupWakeEvent {
    #[default]
    Completed,
    Failed,
    TimedOut,
    ChildCancelled,
}

impl GroupWakeEvent {
    pub(super) fn from_history(kind: &str) -> Option<Self> {
        match kind {
            "ActivityCompleted" => Some(Self::Completed),
            "ActivityFailed" => Some(Self::Failed),
            "ActivityTimedOut" => Some(Self::TimedOut),
            "ChildRunCancelled" => Some(Self::ChildCancelled),
            _ => None,
        }
    }

    fn history_type(self) -> &'static str {
        match self {
            Self::Completed => "ActivityCompleted",
            Self::Failed => "ActivityFailed",
            Self::TimedOut => "ActivityTimedOut",
            Self::ChildCancelled => "ChildRunCancelled",
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct GroupWakeInput {
    pub(super) event_id: String,
    pub(super) history_sequence: i64,
    #[serde(default)]
    pub(super) event_type: GroupWakeEvent,
}

fn group_wake_inputs(payload: &Value) -> Result<Vec<GroupWakeInput>> {
    match payload.get(GROUP_WAKE_INPUTS) {
        Some(value) => Ok(Vec::deserialize(value)?),
        None => Ok(Vec::new()),
    }
}

pub(super) fn has_group_wake_inputs(payload: &Value) -> bool {
    payload.get(GROUP_WAKE_INPUTS).is_some()
}

struct ResumeOutcome {
    event_id: String,
    event_type: &'static str,
    history_sequence: i64,
    applied_turn: Option<i64>,
}

impl InputApplication {
    fn from_row<DB: Backend>(row: &DB::Row) -> Result<Self> {
        Ok(Self {
            history_sequence: DB::number(row, "history_sequence")?,
            turn_sequence: DB::number(row, "turn_sequence")?,
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PortableOpenTurn {
    pub(super) turn_sequence: i64,
    pub(super) workflow_task_id: String,
    pub(super) staged_patch_states: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PortableGroupWakes {
    pub(super) workflow_task_id: String,
    pub(super) history_sequences: Vec<i64>,
}

pub(super) struct ExportProjection {
    pub(super) turns: Vec<OpenTurn>,
    pub(super) inputs: Vec<InputApplication>,
    pub(super) open: Option<PortableOpenTurn>,
    pub(super) group_wakes: Vec<PortableGroupWakes>,
}

impl ExportProjection {
    pub(super) fn capture_group_wakes(&mut self, tasks: &[Value]) -> Result<()> {
        for task in tasks.iter().filter(|task| task["task_type"] == "workflow" && task["status"] == "ready") {
            let history_sequences: Vec<_> = group_wake_inputs(&task["payload"])?.into_iter()
                .map(|wake| wake.history_sequence)
                .filter(|sequence| self.inputs.binary_search_by_key(sequence, |input| input.history_sequence).is_err())
                .collect();
            if !history_sequences.is_empty() {
                let task_id = task["id"].as_str()
                    .ok_or_else(|| refuse(StatusCode::CONFLICT, "workflow_turn_group_wake_mismatch"))?;
                self.group_wakes.push(PortableGroupWakes { workflow_task_id: task_id.to_owned(), history_sequences });
            }
        }
        self.group_wakes.sort_by(|left, right| left.workflow_task_id.cmp(&right.workflow_task_id));
        Ok(())
    }
}

/// A portable task preserves durable enrollment and resume data. The target
/// issues a fresh claim and pagination cursor when it leases the task.
pub(super) fn remove_local_claim_fields(payload: &mut Value) {
    if let Some(fields) = payload.as_object_mut() {
        fields.retain(|key, _| key == ENROLLMENT || !key.starts_with("_server_"));
    }
}

pub(super) fn restore_group_wake_inputs(payload: &mut Value, inputs: &[GroupWakeInput]) {
    payload[GROUP_WAKE_INPUTS] = json!(inputs);
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct HistorySnapshot {
    pub(super) turn_sequence: i64,
    pub(super) history_sequence: i64,
    application_ordinal: i64,
    history_size_bytes: i64,
    history_fan_out: i64,
}

impl HistorySnapshot {
    pub(super) fn write_budget(self, budget: super::history_budget::Config, response: &mut Value) {
        budget.summarize(self.history_sequence, self.history_size_bytes, self.history_fan_out).write_task(response);
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct HistoryCursor {
    task_id: String,
    attempt: i64,
    pub(super) snapshot: HistorySnapshot,
    event_after: i64,
    turn_after: i64,
    input_after: i64,
}

impl HistoryCursor {
    pub(super) fn new(task_id: &str, attempt: i64, snapshot: HistorySnapshot, event_after: i64) -> Self {
        Self { task_id: task_id.into(), attempt, snapshot, event_after, turn_after: 0, input_after: 0 }
    }

    pub(super) fn read(task_id: &str, attempt: i64, turn_sequence: i64, token: &Value, key: &str) -> Result<Self> {
        let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_workflow_turn_history_cursor");
        let encoded = token.as_str().and_then(|token| token.strip_prefix("turns1.")).filter(|token| token.len() <= 512).ok_or_else(invalid)?;
        let (body, signature) = encoded.split_once('.').ok_or_else(invalid)?;
        let bytes = URL_SAFE_NO_PAD.decode(body).map_err(|_| invalid())?;
        let signature = URL_SAFE_NO_PAD.decode(signature).map_err(|_| invalid())?;
        Self::mac(key, &bytes).verify_slice(&signature).map_err(|_| invalid())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if cursor.task_id != task_id || cursor.attempt != attempt || cursor.snapshot.turn_sequence != turn_sequence {
            return Err(invalid());
        }
        Ok(cursor)
    }

    fn mac(key: &str, body: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
        mac.update(b"durable-workflow/workflow-turn-history/v1\0");
        mac.update(body);
        mac
    }

    pub(super) fn token(&self, key: &str) -> Result<String> {
        let body = serde_json::to_vec(self)?;
        Ok(format!("turns1.{}.{}", URL_SAFE_NO_PAD.encode(&body),
            URL_SAFE_NO_PAD.encode(Self::mac(key, &body).finalize().into_bytes())))
    }
}

impl OpenTurn {
    fn new(turn_sequence: i64, history_start_sequence: i64) -> Self {
        Self {
            turn_sequence,
            history_start_sequence,
            history_end_sequence: None,
            patch_states: None,
        }
    }

    pub(super) fn patch_state(&self, manifest: &Value) -> Option<Value> {
        patch_support(manifest)?;
        let states = self.patch_states.as_ref()?;
        Some(json!({"turn_sequence": self.turn_sequence, "states": states}))
    }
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
    pub(super) fn with_workflow_turn_mode(&self, mode: Mode) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.workflow_turn_mode = mode;
        #[cfg(debug_assertions)]
        if mode == Mode::GroupedInputFixture {
            store.grouped_timeout_fixture.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        store
    }

    /// Use the same transition as the lease. The start cut belongs to the
    /// first attempt, and later claims of the same open turn keep it.
    pub(super) async fn record_workflow_turn_claim(
        &self,
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task_id: &str,
        queue: &str,
        enrolled_at_start: bool,
    ) -> Result<Claim> {
        let run_id = DB::string(run, "id")?;
        let latest = Self::query("SELECT turn_sequence,history_start_sequence,writing_task_id,staged_patch_states FROM dw_workflow_turns WHERE workflow_run_id=$1 ORDER BY turn_sequence DESC LIMIT 1")
            .bind(&run_id).fetch_optional(&mut **tx).await?;
        let ordinal = match latest {
            None if !enrolled_at_start => return Ok(Claim::Legacy),
            None => 1,
            Some(row) => {
                let ordinal = DB::number(&row, "turn_sequence")?;
                if let Some(writer) = DB::optional_string(&row, "writing_task_id")? {
                    return Ok(if writer == task_id {
                        let mut turn = OpenTurn::new(
                            ordinal,
                            DB::number(&row, "history_start_sequence")?,
                        );
                        turn.patch_states = DB::optional_document_row(&row, "staged_patch_states")?;
                        Claim::Open(turn)
                    } else {
                        Claim::OtherWriter
                    });
                }
                ordinal.checked_add(1).ok_or_else(|| {
                    refuse(StatusCode::CONFLICT, "workflow_turn_sequence_exhausted")
                })?
            }
        };
        let cut = DB::number(run, "last_history_sequence")?;
        let mut turn = OpenTurn::new(ordinal, cut);
        if self.workflow_turn_mode.negotiates() {
            turn.patch_states = Some(self.staged_patch_states(tx, queue).await?);
        }
        let patch_states = turn.patch_states.as_ref().map(DB::document);
        Self::query("INSERT INTO dw_workflow_turns(workflow_run_id,turn_sequence,history_start_sequence,writing_task_id,open_guard,staged_patch_states) VALUES ($1,$2,$3,$4,1,$5)")
            .bind(&run_id).bind(ordinal).bind(cut).bind(task_id).bind(patch_states)
            .execute(&mut **tx).await?;
        Ok(Claim::Open(turn))
    }

    pub(super) async fn validate_staged_patch_marker(
        &self, tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, task: &DB::Row, marker: &Value,
    ) -> Result<bool> {
        if !self.workflow_turn_mode.negotiates() {
            return Ok(false);
        }
        let id = marker["change_id"].as_str().expect("normalized version marker");
        for recorded in Self::staged_patch_markers(&mut **tx, run_id).await? {
            if DB::string(&recorded, "change_id")? == id {
                return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patch_already_recorded"));
            }
        }
        let queue = DB::string(task, "queue")?;
        let states = self.staged_patch_states(tx, &queue).await?;
        let current = states.get(id).and_then(Value::as_str);
        let unready = || refuse(StatusCode::CONFLICT, "staged_workflow_patch_unready");
        if current == Some("unready") {
            return Err(unready());
        }
        let payload = DB::document_row(task, "payload")?;
        let frozen = if let Some(ordinal) = payload[CLAIM_ORDINAL].as_i64() {
            let row = Self::query("SELECT staged_patch_states FROM dw_workflow_turns
                WHERE workflow_run_id=$1 AND turn_sequence=$2 AND writing_task_id=$3")
                .bind(run_id).bind(ordinal).bind(task_id).fetch_optional(&mut **tx).await?;
            row.as_ref().map(|row| DB::optional_document_row(row, "staged_patch_states")).transpose()?.flatten()
        } else { None };
        let frozen = frozen.as_ref().and_then(|states| states.get(id)).and_then(Value::as_str);
        let version = match (current, frozen) {
            (None, None) => return Ok(false),
            (Some("inactive" | "active"), Some("inactive")) => -1,
            (Some("active"), Some("active")) => 1,
            _ => return Err(unready()),
        };
        if marker["version"] != version || marker["min_supported"] != -1 || marker["max_supported"] != 1 {
            return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patch_marker_mismatch"));
        }
        Ok(true)
    }

    async fn staged_patch_markers(connection: &mut DB::Connection, run_id: &str) -> Result<Vec<DB::Row>> {
        Ok(Self::query("SELECT change_id FROM dw_staged_workflow_patch_markers WHERE workflow_run_id=$1")
            .bind(run_id).fetch_all(connection).await?)
    }

    pub(super) async fn workflow_reader_registration_token(
        &self, connection: &mut DB::Connection, worker: &str,
    ) -> Result<Option<String>> {
        let namespace = self.namespace.as_ref();
        let row = Self::query("SELECT token,namespace,worker_id FROM dw_worker_registration_incarnations
            WHERE namespace=$1 AND worker_id=$2 AND status='active' ORDER BY created_at DESC LIMIT 1")
            .bind(namespace).bind(worker).fetch_optional(connection).await?;
        let Some(row) = row else { return Ok(None); };
        if DB::string(&row, "namespace")? != namespace || DB::string(&row, "worker_id")? != worker {
            return Ok(None);
        }
        Ok(Some(DB::string(&row, "token")?))
    }

    pub(super) async fn staged_patch_claim_allowed(
        &self, connection: &mut DB::Connection, payload: &Value, worker: &str,
    ) -> Result<bool> {
        let Some(rejected) = payload[PATCH_REFUSALS][worker]["incarnation"].as_str() else {
            return Ok(true);
        };
        let token = self.workflow_reader_registration_token(connection, worker).await?;
        Ok(token.is_some_and(|token| incarnation_digest(&token) != rejected))
    }

    pub(super) async fn bind_staged_patch_claim(
        &self, connection: &mut DB::Connection, payload: &mut Value, manifest: &Value, worker: &str,
    ) -> Result<()> {
        if !self.workflow_turn_mode.negotiates() {
            return Ok(());
        }
        payload.as_object_mut().expect("normalized workflow task payload").shift_remove(PATCH_CLAIM_INCARNATION);
        if patch_support(manifest).is_some()
            && let Some(token) = self.workflow_reader_registration_token(connection, worker).await?
        {
            payload[PATCH_CLAIM_INCARNATION] = json!(incarnation_digest(&token));
        }
        Ok(())
    }

    pub(super) async fn release_unsupported_workflow_patch(&self, task_id: &str, body: Value) -> Result<Value> {

        if !self.workflow_turn_mode.negotiates() {
            return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patches_not_negotiated"));
        }
        super::store::workflow_task_failure_shape(&body)?;
        let worker = super::text(&body, "lease_owner")?;
        let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_staged_workflow_patch_release");
        let (change_id, version, supplied) = unsupported_patch_report(&body)?;
        let lost = || refuse(StatusCode::CONFLICT, "worker_registration_lost_authority");
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        let token = self.workflow_reader_registration_token(&mut tx, worker).await?.ok_or_else(lost)?;
        if !super::constant_time::eq_str(&token, supplied) {
            return Err(lost());
        }
        let run_id = DB::string(&task, "workflow_run_id")?;
        let attempt = &body["workflow_task_attempt"];
        let receipt = json!({"task_id":task_id,"run_id":run_id,"workflow_task_attempt":attempt,
            "outcome":"released","recorded":true,"reason":UNSUPPORTED_PATCH});
        let mut payload = DB::document_row(&task, "payload")?;
        let incarnation = incarnation_digest(&token);
        let released = json!({"incarnation":incarnation,"attempt":attempt,"change_id":change_id,"recorded_version":version});
        if DB::string(&task, "status")? == "ready" && *attempt == DB::number(&task, "attempt_count")?
            && payload[PATCH_REFUSALS][worker] == released
        {
            return Ok(receipt);
        }
        Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds).await?;
        if payload[PATCH_CLAIM_INCARNATION] != incarnation {
            return Err(lost());
        }
        Self::active_run(&mut tx, &run_id).await?;
        let snapshot: HistorySnapshot = serde_json::from_value(payload[CLAIM_SNAPSHOT].clone())?;
        if !Self::has_staged_patch_marker(&mut tx, &run_id, snapshot.history_sequence, change_id, version).await? {
            return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patch_release_marker_mismatch"));
        }
        let refusals = payload.as_object_mut().ok_or_else(invalid)?
            .entry(PATCH_REFUSALS).or_insert_with(|| json!({}));
        refusals.as_object_mut().ok_or_else(invalid)?.insert(worker.to_owned(), released);
        Self::release_workflow_reader_lease(&mut tx, task_id, &run_id, &payload, UNSUPPORTED_PATCH).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(receipt)
    }

    /// Return the same logical task to polling without recording a workflow failure.
    pub(super) async fn release_workflow_reader_lease(
        tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, payload: &Value, reason: &str,
    ) -> Result<()> {
        let now = super::store::now();
        Self::query("UPDATE workflow_tasks SET status='ready',lease_owner=NULL,leased_at=NULL,lease_expires_at=NULL,
            sticky_worker_id=NULL,sticky_until=NULL,sticky_replay_mode=NULL,sticky_claimed_at=NULL,
            last_error=$1,payload=$2,ready_origin_at=$3,updated_at=$4 WHERE id=$5")
            .bind(reason).bind(DB::document(payload)).bind(DB::bind_time(now)).bind(DB::bind_time(now))
            .bind(task_id).execute(&mut **tx).await?;
        tx.summary_changed(run_id);
        Ok(())
    }

    pub(super) async fn staged_patches_replayable(
        connection: &mut DB::Connection, run_id: &str, manifest: &Value,
    ) -> Result<bool> {
        Self::staged_patches_replayable_through(connection, run_id, manifest, DB::HISTORY_SEQUENCE_MAX).await
    }

    async fn staged_patch_markers_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<Vec<DB::Row>> {
        Ok(Self::query(STAGED_PATCH_MARKERS_SQL)
            .bind(run_id).bind(cutoff).fetch_all(connection).await?)
    }

    pub(super) async fn has_staged_patch_marker(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64, change_id: &str, version: i64,
    ) -> Result<bool> {
        for marker in Self::staged_patch_markers_through(connection, run_id, cutoff).await? {
            if DB::string(&marker, "change_id")? == change_id && DB::number(&marker, "version")? == version {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) async fn staged_patches_replayable_through(
        connection: &mut DB::Connection, run_id: &str, manifest: &Value, cutoff: i64,
    ) -> Result<bool> {
        let ids = patch_support(manifest).unwrap_or_default();
        for marker in Self::staged_patch_markers_through(connection, run_id, cutoff).await? {
            let id = DB::string(&marker, "change_id")?;
            if !ids.iter().any(|declared| declared.as_str() == Some(&id)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A retained or imported writer keeps its frozen ready decisions. A
    /// replacement must understand those changes as well as committed ones.
    pub(super) async fn staged_open_turn_replayable(
        connection: &mut DB::Connection, run_id: &str, manifest: &Value,
    ) -> Result<bool> {
        let Some(row) = Self::query(OPEN_TURN_PATCH_STATES_SQL)
            .bind(run_id).fetch_optional(connection).await?
        else {
            return Ok(true);
        };
        let states = DB::optional_document_row(&row, "staged_patch_states")?;
        Ok(states.as_ref().and_then(Value::as_object).is_none_or(|states| {
            states.iter().all(|(id, state)| state == "unready" || staged_patch_declared(manifest, id))
        }))
    }

    pub(super) async fn bind_staged_patch_marker(
        tx: &mut Transaction<'_, DB>, run_id: &str, event_id: &str, change_id: &str, version: i64,
    ) -> Result<()> {
        tx.charge_rows(1)?;
        let added = Self::query("INSERT INTO dw_staged_workflow_patch_markers(workflow_run_id,history_sequence,change_id,version)
            SELECT workflow_run_id,sequence,$1,$2 FROM workflow_history_events
            WHERE workflow_run_id=$3 AND id=$4 AND event_type='VersionMarkerRecorded'")
            .bind(change_id).bind(version).bind(run_id).bind(event_id).execute(&mut **tx).await?;
        if DB::affected(added) != 1 {
            return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patch_marker_mismatch"));
        }
        Ok(())
    }

    pub(super) async fn record_workflow_turn_input(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        event_id: &str,
    ) -> Result<()> {
        Self::insert_workflow_turn_input(tx, run_id, ordinal, task_id, event_id, None).await
    }

    pub(super) async fn stamp_grouped_activity_wake(
        tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, activity_id: &str, metadata: &Value,
    ) -> Result<()> {
        let event = Self::query(DB::ACTIVITY_RESULT_EVENT_SQL)
            .bind(run_id).bind(activity_id).bind(activity_id)
            .fetch_one(&mut **tx).await?;
        if let Some(input) = Self::group_wake_input(tx, run_id, &event, metadata).await? {
            Self::stamp_group_wake(tx, run_id, task_id, input).await?;
        }
        Ok(())
    }

    pub(super) async fn grouped_child_cancellation_wake(
        tx: &mut Transaction<'_, DB>, run_id: &str, event_id: &str, metadata: &Value,
    ) -> Result<Option<GroupWakeInput>> {
        let event = Self::query("SELECT id,sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND id=$2 AND event_type='ChildRunCancelled'")
            .bind(run_id).bind(event_id).fetch_one(&mut **tx).await?;
        Self::group_wake_input(tx, run_id, &event, metadata).await
    }

    async fn group_wake_input(
        tx: &mut Transaction<'_, DB>, run_id: &str, event: &DB::Row, metadata: &Value,
    ) -> Result<Option<GroupWakeInput>> {
        let mismatch = || refuse(StatusCode::CONFLICT, "workflow_turn_group_wake_mismatch");
        let kind = DB::string(event, "event_type")?;
        let wake = GroupWakeEvent::from_history(&kind).ok_or_else(mismatch)?;
        let history_sequence = DB::number(event, "sequence")?;
        if !matches!(wake, GroupWakeEvent::Completed) {
            let group_id = metadata["parallel_group_path"][0]["parallel_group_id"]
                .as_str().ok_or_else(mismatch)?;
            let mut group = super::all_groups::AllHistory::default();
            let rows = Self::query(DB::PARALLEL_GROUP_HISTORY_SQL)
                .bind(run_id).bind(history_sequence).bind(group_id).fetch_all(&mut **tx).await?;
            for row in rows {
                group.group_wake(&DB::string(&row, "event_type")?, &DB::document_row(&row, "payload")?)?;
            }
            if !group.group_wake(&kind, &DB::document_row(event, "payload")?)? {
                return Ok(None);
            }
        }
        Ok(Some(GroupWakeInput { event_id: DB::string(event, "id")?, history_sequence, event_type: wake }))
    }

    pub(super) async fn stamp_group_wake(
        tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, input: GroupWakeInput,
    ) -> Result<()> {
        let mismatch = || refuse(StatusCode::CONFLICT, "workflow_turn_group_wake_mismatch");
        let task = Self::query("SELECT payload FROM workflow_tasks WHERE id=$1 AND workflow_run_id=$2 AND status='ready'")
            .bind(task_id).bind(run_id).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
        let mut payload = DB::document_row(&task, "payload")?;
        let mut inputs = group_wake_inputs(&payload)?;
        if inputs.iter().any(|existing| existing.history_sequence == input.history_sequence) {
            return Ok(());
        }
        inputs.push(input);
        inputs.sort_by_key(|input| input.history_sequence);
        payload[GROUP_WAKE_INPUTS] = json!(inputs);
        Self::query("UPDATE workflow_tasks SET payload=$1 WHERE id=$2")
            .bind(DB::document(&payload)).bind(task_id).execute(&mut **tx).await?;
        Ok(())
    }

    pub(super) async fn pending_group_wake_inputs(
        tx: &mut Transaction<'_, DB>, run_id: &str, turn: &OpenTurn, task: &Value,
    ) -> Result<Vec<InputApplication>> {
        let mut pending = Vec::new();
        for wake in group_wake_inputs(task)? {
            if wake.history_sequence > turn.history_start_sequence {
                return Err(refuse(StatusCode::CONFLICT, "workflow_turn_group_wake_mismatch"));
            }
            if Self::workflow_turn_input_application(tx, run_id, wake.history_sequence).await?.is_none() {
                pending.push(InputApplication {
                    history_sequence: wake.history_sequence,
                    turn_sequence: turn.turn_sequence,
                });
            }
        }
        Ok(pending)
    }

    pub(super) async fn record_group_wake_inputs(
        tx: &mut Transaction<'_, DB>, run_id: &str, ordinal: i64, task_id: &str, task: &Value,
    ) -> Result<()> {
        for wake in group_wake_inputs(task)? {
            let applied_turn = Self::workflow_turn_input_application(tx, run_id, wake.history_sequence).await?;
            let outcome = ResumeOutcome {
                event_id: wake.event_id,
                event_type: wake.event_type.history_type(),
                history_sequence: wake.history_sequence,
                applied_turn,
            };
            Self::record_resume_outcome(tx, run_id, ordinal, task_id, Some(outcome), "workflow_turn_group_wake_mismatch").await?;
        }
        Ok(())
    }

    async fn latest_application(
        connection: &mut DB::Connection, run_id: &str, turn_sequence: i64,
    ) -> Result<i64> {
        Ok(Self::scalar("SELECT COALESCE(MAX(application_ordinal),0) FROM dw_workflow_turn_inputs WHERE workflow_run_id=$1 AND turn_sequence=$2")
            .bind(run_id).bind(turn_sequence).fetch_one(connection).await?)
    }

    pub(super) async fn workflow_turn_history_snapshot(
        tx: &mut Transaction<'_, DB>, run_id: &str, turn_sequence: i64, history_sequence: i64,
    ) -> Result<HistorySnapshot> {
        let application_ordinal = Self::latest_application(&mut **tx, run_id, turn_sequence).await?;
        let budget = Self::workflow_history_budget(tx, run_id, history_sequence).await?;
        Ok(HistorySnapshot { turn_sequence, history_sequence, application_ordinal,
            history_size_bytes: budget.history_size_bytes, history_fan_out: budget.history_fan_out })
    }

    pub(super) async fn workflow_turn_export(
        connection: &mut DB::Connection, run_id: &str,
    ) -> Result<ExportProjection> {
        let mut projection = Self::workflow_turn_projection_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?;
        if let Some(tail) = projection.turns.last().filter(|turn| turn.history_end_sequence.is_none()) {
            let row = Self::query("SELECT writing_task_id,staged_patch_states FROM dw_workflow_turns WHERE workflow_run_id=$1 AND turn_sequence=$2 AND open_guard=1")
                .bind(run_id).bind(tail.turn_sequence).fetch_one(connection).await?;
            let states = DB::optional_document_row(&row, "staged_patch_states")?;
            projection.open = Some(PortableOpenTurn {
                turn_sequence: tail.turn_sequence,
                workflow_task_id: DB::string(&row, "writing_task_id")?,
                staged_patch_states: states.map(serde_json::from_value).transpose()?.unwrap_or_default(),
            });
        }
        Ok(projection)
    }

    pub(super) async fn workflow_turn_projection_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<ExportProjection> {
        let turn_rows = Self::query("SELECT turn_sequence,history_start_sequence,history_end_sequence
            FROM dw_workflow_turns WHERE workflow_run_id=$1 AND history_start_sequence<=$2 ORDER BY turn_sequence")
            .bind(run_id).bind(cutoff).fetch_all(&mut *connection).await?;
        let turns: Vec<OpenTurn> = turn_rows.iter().map(|row| Ok(OpenTurn {
            turn_sequence: DB::number(row, "turn_sequence")?,
            history_start_sequence: DB::number(row, "history_start_sequence")?,
            history_end_sequence: DB::optional_number(row, "history_end_sequence")?.filter(|end| *end <= cutoff),
            patch_states: None,
        })).collect::<Result<_>>()?;
        let input_rows = Self::query("SELECT history_sequence,turn_sequence FROM dw_workflow_turn_inputs
            WHERE workflow_run_id=$1 AND history_sequence<=$2 AND turn_sequence<=$3 ORDER BY history_sequence")
            .bind(run_id).bind(cutoff).bind(turns.last().map_or(0, |turn| turn.turn_sequence))
            .fetch_all(connection).await?;
        let inputs = input_rows.iter().map(InputApplication::from_row::<DB>).collect::<Result<_>>()?;
        Ok(ExportProjection { turns, inputs, open: None, group_wakes: Vec::new() })
    }

    pub(super) async fn has_child_turn_input_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<bool> {
        Ok(Self::query(DB::PLAIN_CHILD_TURN_INPUT_SQL)
            .bind(run_id).bind(cutoff).bind(cutoff).fetch_optional(connection).await?.is_some())
    }

    pub(super) async fn requires_group_inputs_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<bool> {
        Ok(Self::query(DB::GROUP_TURN_INPUT_SQL)
            .bind(run_id).bind(cutoff).bind(run_id).bind(cutoff).bind(cutoff)
            .fetch_optional(connection).await?.is_some())
    }

    pub(super) async fn group_wakes_enabled(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        Ok(tx.workflow_turn_enrollment.records_group_wakes() || Self::query(
            "SELECT 1 FROM dw_group_input_requirements WHERE workflow_run_id=$1",
        ).bind(run_id).fetch_optional(&mut **tx).await?.is_some())
    }

    pub(super) async fn mark_group_input_authoring(
        tx: &mut Transaction<'_, DB>, run_id: &str, task: &Value, payload: &mut Value, kind: &str,
    ) -> Result<()> {
        if task[CLAIM_ORDINAL].as_i64().is_none() || !super::all_groups::records_member_wake(payload, kind) {
            return Ok(());
        }
        // A new contract starts at the first grouped activity or child
        // schedule. Older histories keep their original replay semantics.
        if tx.workflow_turn_enrollment.records_group_wakes()
            || task[CLAIM_GROUP_AUTHORING] == true
                && !Self::group_wakes_enabled(tx, run_id).await?
                && Self::query(DB::GROUPED_SCHEDULE_SQL).bind(run_id).fetch_optional(&mut **tx).await?.is_none()
        {
            payload[GROUP_INPUT_AUTHORING] = json!(true);
        }
        Ok(())
    }

    /// The run transition serializes inserts. Appends arrive in history order,
    /// and import supplies its first validated marker.
    pub(super) async fn record_group_input_requirement(
        tx: &mut Transaction<'_, DB>, run_id: &str, sequence: i64,
    ) -> Result<()> {
        Self::query("INSERT INTO dw_group_input_requirements(workflow_run_id,first_history_sequence)
            SELECT $1,$2 WHERE NOT EXISTS (SELECT 1 FROM dw_group_input_requirements WHERE workflow_run_id=$3)")
            .bind(run_id).bind(sequence).bind(run_id).execute(&mut **tx).await?;
        Ok(())
    }

    pub(super) async fn write_workflow_turn_history_page(
        connection: &mut DB::Connection, run_id: &str, namespace: &str, mut cursor: HistoryCursor,
        size: i64, cursor_key: &str, response: &mut Value,
    ) -> Result<()> {
        let snapshot = cursor.snapshot;
        let (mut events, event_next) = Self::history_page_through(connection, run_id, cursor.event_after, size, snapshot.history_sequence).await?;
        Self::present_task_history_at(connection, run_id, namespace, &mut events, Some(snapshot)).await?;
        let turns = Self::query("SELECT turn_sequence,history_start_sequence,history_end_sequence FROM dw_workflow_turns WHERE workflow_run_id=$1 AND turn_sequence>$2 AND turn_sequence<=$3 ORDER BY turn_sequence LIMIT $4")
            .bind(run_id).bind(cursor.turn_after).bind(snapshot.turn_sequence).bind(size).fetch_all(&mut *connection).await?;
        let mut projected_turns = Vec::with_capacity(turns.len());
        for row in &turns {
            let ordinal = DB::number(row, "turn_sequence")?;
            if cursor.turn_after.checked_add(1) != Some(ordinal) {
                return Err(refuse(StatusCode::CONFLICT, "workflow_turn_history_gap"));
            }
            let mut turn = OpenTurn::new(ordinal, DB::number(row, "history_start_sequence")?);
            if ordinal < snapshot.turn_sequence {
                turn.history_end_sequence = DB::optional_number(row, "history_end_sequence")?;
            }
            projected_turns.push(turn);
            cursor.turn_after = ordinal;
        }
        if turns.len() < size as usize && cursor.turn_after < snapshot.turn_sequence {
            return Err(refuse(StatusCode::CONFLICT, "workflow_turn_history_gap"));
        }
        let rows = Self::query("SELECT history_sequence,turn_sequence FROM dw_workflow_turn_inputs
            WHERE workflow_run_id=$1 AND history_sequence>$2 AND history_sequence<=$3
            AND (turn_sequence<$4 OR (turn_sequence=$5 AND application_ordinal<=$6)) ORDER BY history_sequence LIMIT $7")
            .bind(run_id).bind(cursor.input_after).bind(snapshot.history_sequence)
            .bind(snapshot.turn_sequence).bind(snapshot.turn_sequence).bind(snapshot.application_ordinal)
            .bind(size + 1).fetch_all(&mut *connection).await?;
        let input_more = rows.len() as i64 > size;
        let mut inputs = Vec::with_capacity(rows.len().min(size as usize));
        for row in rows.iter().take(size as usize) {
            let input = InputApplication::from_row::<DB>(row)?;
            cursor.input_after = input.history_sequence;
            inputs.push(input);
        }
        cursor.event_after = event_next.unwrap_or(snapshot.history_sequence);
        let more = event_next.is_some() || cursor.turn_after < snapshot.turn_sequence || input_more;
        response["history_events"] = json!(events);
        response["workflow_task_turns"] = json!(projected_turns);
        response["workflow_task_turn_inputs"] = json!(inputs);
        response["next_history_page_token"] = if more { json!(cursor.token(cursor_key)?) } else { Value::Null };
        Ok(())
    }

    /// The claim can read the input it will apply when its transition commits.
    /// A retained checkpoint can have made that application durable already.
    pub(super) async fn pending_workflow_turn_input(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        turn: &OpenTurn,
        task: &Value,
    ) -> Result<Option<InputApplication>> {
        let outcome = if let Some(activity) = task["activity_execution_id"].as_str() {
            Self::workflow_turn_activity_outcome(tx, run_id, activity).await?
        } else if task["resume_source_kind"] == "timer" {
            let timer = super::text(task, "resume_source_id")?;
            Self::workflow_turn_timer_outcome(tx, run_id, timer).await?
        } else if task.get(CHILD_RESUME_EVENT).is_some() {
            Some(Self::workflow_turn_child_outcome(tx, run_id, turn.turn_sequence, task).await?)
        } else if task["resume_source_kind"] == "workflow_signal" {
            let signal = super::text(task, "workflow_signal_id")?;
            if let Some(history_sequence) = Self::pending_signal_receipt(tx, run_id, signal).await?
                && history_sequence <= turn.history_start_sequence
            {
                return Ok(Some(InputApplication { history_sequence, turn_sequence: turn.turn_sequence }));
            }
            None
        } else if task[CLAIM_OUTCOME_AUTHORING] == true {
            Self::workflow_turn_command_outcome(tx, run_id, turn.turn_sequence, task).await?
        } else {
            None
        };
        Ok(outcome.filter(|outcome| outcome.applied_turn.is_none()
            && outcome.history_sequence <= turn.history_start_sequence).map(|outcome| InputApplication {
            history_sequence: outcome.history_sequence,
            turn_sequence: turn.turn_sequence,
        }))
    }

    async fn pending_signal_receipt(
        tx: &mut Transaction<'_, DB>, run_id: &str, signal: &str,
    ) -> Result<Option<i64>> {
        let received = Self::query("SELECT id FROM workflow_signal_records WHERE workflow_run_id=$1 AND id=$2 AND status='received'")
            .bind(run_id).bind(signal).fetch_optional(&mut **tx).await?;
        let Some(received) = received else { return Ok(None); };
        if DB::string(&received, "id")? != signal {
            return Ok(None);
        }
        let receipt = Self::query(DB::SIGNAL_RECEIVED_SEQUENCE_SQL)
            .bind(run_id).bind(signal).fetch_optional(&mut **tx).await?;
        let Some(receipt) = receipt else { return Ok(None); };
        let sequence = DB::number(&receipt, "sequence")?;
        if Self::workflow_turn_input_application(tx, run_id, sequence).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(sequence))
    }

    async fn workflow_turn_input_application(
        tx: &mut Transaction<'_, DB>, run_id: &str, sequence: i64,
    ) -> Result<Option<i64>> {
        Ok(Self::scalar("SELECT turn_sequence FROM dw_workflow_turn_inputs WHERE workflow_run_id=$1 AND history_sequence=$2")
            .bind(run_id).bind(sequence).fetch_optional(&mut **tx).await?)
    }

    pub(super) async fn record_workflow_turn_child(
        tx: &mut Transaction<'_, DB>, run_id: &str, ordinal: i64, task_id: &str, task: &Value,
    ) -> Result<()> {
        let outcome = Self::workflow_turn_child_outcome(tx, run_id, ordinal, task).await?;
        Self::record_resume_outcome(tx, run_id, ordinal, task_id, Some(outcome), "workflow_turn_child_outcome_mismatch").await
    }

    async fn workflow_turn_child_outcome(
        tx: &mut Transaction<'_, DB>, run_id: &str, ordinal: i64, task: &Value,
    ) -> Result<ResumeOutcome> {
        let mismatch = || refuse(StatusCode::CONFLICT, "workflow_turn_child_outcome_mismatch");
        let id = task[CHILD_RESUME_EVENT].as_str().ok_or_else(mismatch)?;
        let row = Self::query("SELECT e.event_type,e.sequence,e.payload,t.history_start_sequence,p.history_end_sequence,i.turn_sequence
            FROM dw_workflow_turns t
            JOIN dw_workflow_turns p ON p.workflow_run_id=t.workflow_run_id AND p.turn_sequence=t.turn_sequence-1
            JOIN workflow_history_events e ON e.workflow_run_id=t.workflow_run_id
            LEFT JOIN dw_workflow_turn_inputs i ON i.workflow_run_id=e.workflow_run_id AND i.history_sequence=e.sequence
            WHERE t.workflow_run_id=$1 AND t.turn_sequence=$2 AND e.id=$3")
            .bind(run_id).bind(ordinal).bind(id).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
        let event_type = child_terminal_kind(&DB::string(&row, "event_type")?).ok_or_else(mismatch)?;
        let history_sequence = DB::number(&row, "sequence")?;
        if !plain_child_resume_matches(task, event_type, &DB::document_row(&row, "payload")?)
            || !child_result_in_turn_gap(history_sequence, DB::optional_number(&row, "history_end_sequence")?,
                DB::number(&row, "history_start_sequence")?)
        {
            return Err(mismatch());
        }
        Ok(ResumeOutcome {
            event_id: id.to_owned(),
            event_type,
            history_sequence,
            applied_turn: DB::optional_number(&row, "turn_sequence")?,
        })
    }

    /// Server #1906: the outcome a `service_call` or `external_signal` task
    /// resumes on, when an authorized claim applies it.
    pub(super) async fn record_workflow_turn_command_outcome(
        tx: &mut Transaction<'_, DB>, run_id: &str, ordinal: i64, task_id: &str, task: &Value,
    ) -> Result<()> {
        let outcome = Self::workflow_turn_command_outcome(tx, run_id, ordinal, task).await?;
        Self::record_resume_outcome(tx, run_id, ordinal, task_id, outcome, "workflow_turn_command_outcome_mismatch").await
    }

    /// The resuming command's outcome event, when it lies after the previous
    /// turn's start and no later than this turn's: recorded by the previous
    /// turn, or delivered before this one started. That is the first turn
    /// starting at or after the outcome, the turn an SDK infers without the
    /// input. An outcome a turn in between already read stays unrecorded.
    async fn workflow_turn_command_outcome(
        tx: &mut Transaction<'_, DB>, run_id: &str, ordinal: i64, task: &Value,
    ) -> Result<Option<ResumeOutcome>> {
        let resume = task["resume_source_kind"].as_str().unwrap_or_default();
        let Some(event_type) = task["workflow_event_type"].as_str().and_then(|kind| command_outcome_kind(resume, kind)) else {
            return Ok(None);
        };
        let rows = Self::query(OUTCOME_EVENT_SQL).bind(run_id).bind(ordinal).bind(event_type).fetch_all(&mut **tx).await?;
        let mut matched = None;
        for row in &rows {
            if command_outcome_matches(task, &DB::document_row(row, "payload")?) {
                if matched.is_some() {
                    return Err(refuse(StatusCode::CONFLICT, "workflow_turn_command_outcome_mismatch"));
                }
                matched = Some(row);
            }
        }
        let Some(event) = matched else { return Ok(None); };
        Ok(Some(ResumeOutcome {
            event_id: DB::string(event, "id")?,
            event_type,
            history_sequence: DB::number(event, "sequence")?,
            applied_turn: DB::optional_number(event, "turn_sequence")?,
        }))
    }

    pub(super) async fn has_outcome_turn_input_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<bool> {
        Ok(Self::query(OUTCOME_TURN_INPUT_SQL)
            .bind(run_id).bind(cutoff).bind(cutoff).fetch_optional(connection).await?.is_some())
    }

    pub(super) async fn record_workflow_turn_timer(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        timer_id: &str,
    ) -> Result<()> {
        let outcome = Self::workflow_turn_timer_outcome(tx, run_id, timer_id).await?;
        Self::record_resume_outcome(tx, run_id, ordinal, task_id, outcome, "workflow_turn_timer_outcome_mismatch").await
    }

    /// Receipt-ordered waits resolve later with their own application event.
    async fn workflow_turn_timer_outcome(
        tx: &mut Transaction<'_, DB>, run_id: &str, timer_id: &str,
    ) -> Result<Option<ResumeOutcome>> {
        let events = Self::query(DB::WORKFLOW_TURN_TIMER_SQL)
            .bind(run_id)
            .bind(timer_id)
            .fetch_all(&mut **tx)
            .await?;
        let [event] = events.as_slice() else {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_timer_outcome_mismatch",
            ));
        };
        if super::wait_timeouts::uses_condition_input_order(&DB::document_row(event, "payload")?) {
            return Ok(None);
        }
        Ok(Some(ResumeOutcome {
            event_id: DB::string(event, "id")?,
            event_type: "TimerFired",
            history_sequence: DB::number(event, "sequence")?,
            applied_turn: DB::optional_number(event, "turn_sequence")?,
        }))
    }

    pub(super) async fn record_workflow_turn_activity(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        activity_id: &str,
    ) -> Result<()> {
        let outcome = Self::workflow_turn_activity_outcome(tx, run_id, activity_id).await?;
        Self::record_resume_outcome(tx, run_id, ordinal, task_id, outcome, "workflow_turn_activity_outcome_mismatch").await
    }

    async fn workflow_turn_activity_outcome(
        tx: &mut Transaction<'_, DB>, run_id: &str, activity_id: &str,
    ) -> Result<Option<ResumeOutcome>> {
        let mismatch = || refuse(StatusCode::CONFLICT, "workflow_turn_activity_outcome_mismatch");
        let event = Self::query(DB::ACTIVITY_RESULT_EVENT_SQL)
            .bind(run_id).bind(activity_id).bind(activity_id)
            .fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
        let payload = DB::document_row(&event, "payload")?;
        if payload.get("parallel_group_id").is_some() {
            // A group wakeup can be coalesced and can represent several member outcomes.
            return Ok(None);
        }
        let event_type = match DB::string(&event, "event_type")?.as_str() {
            "ActivityCompleted" => "ActivityCompleted",
            "ActivityFailed" => "ActivityFailed",
            "ActivityTimedOut" => "ActivityTimedOut",
            _ => return Err(mismatch()),
        };
        let history_sequence = DB::number(&event, "sequence")?;
        Ok(Some(ResumeOutcome {
            event_id: DB::string(&event, "id")?,
            event_type,
            history_sequence,
            applied_turn: Self::workflow_turn_input_application(tx, run_id, history_sequence).await?,
        }))
    }

    async fn record_resume_outcome(
        tx: &mut Transaction<'_, DB>, run_id: &str, ordinal: i64, task_id: &str,
        outcome: Option<ResumeOutcome>, mismatch: &'static str,
    ) -> Result<()> {
        let Some(outcome) = outcome else { return Ok(()); };
        if let Some(applied) = outcome.applied_turn {
            return if applied <= ordinal { Ok(()) } else { Err(refuse(StatusCode::CONFLICT, mismatch)) };
        }
        Self::insert_workflow_turn_input(tx, run_id, ordinal, task_id, &outcome.event_id, Some(outcome.event_type)).await
    }

    async fn insert_workflow_turn_input(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        event_id: &str,
        earlier_event_type: Option<&str>,
    ) -> Result<()> {
        tx.charge_rows(1)?;
        let application = Self::latest_application(&mut **tx, run_id, ordinal).await?.checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "workflow_turn_application_ordinal_exhausted"))?;
        let changed = Self::query("INSERT INTO dw_workflow_turn_inputs(workflow_run_id,history_sequence,turn_sequence,application_ordinal)
            SELECT t.workflow_run_id,e.sequence,t.turn_sequence,$1 FROM dw_workflow_turns t
            JOIN workflow_history_events e ON e.workflow_run_id=t.workflow_run_id
            WHERE t.workflow_run_id=$2 AND t.turn_sequence=$3 AND t.writing_task_id=$4 AND t.open_guard=1 AND e.id=$5
            AND (e.workflow_task_id=t.writing_task_id OR (e.event_type=$6 AND e.sequence<=t.history_start_sequence))")
            .bind(application).bind(run_id).bind(ordinal).bind(task_id).bind(event_id).bind(earlier_event_type).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_application_mismatch",
            ));
        }
        Ok(())
    }

    pub(super) async fn transfer_workflow_turn(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        replacement_id: &str,
    ) -> Result<()> {
        let changed = Self::query("UPDATE dw_workflow_turns SET writing_task_id=$1 WHERE workflow_run_id=$2 AND turn_sequence=$3 AND writing_task_id=$4 AND open_guard=1")
            .bind(replacement_id).bind(run_id).bind(ordinal).bind(task_id).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_writer_mismatch",
            ));
        }
        Ok(())
    }

    /// Close after applying the completion and before claiming any carried
    /// successor. The task's existing attempt receipt fences exact retries.
    pub(super) async fn advance_workflow_turn(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
    ) -> Result<()> {
        tx.charge_rows(1)?;
        let changed = Self::query("UPDATE dw_workflow_turns SET history_end_sequence=(SELECT last_history_sequence FROM workflow_runs WHERE id=$1),writing_task_id=NULL,open_guard=NULL WHERE workflow_run_id=$2 AND turn_sequence=$3 AND writing_task_id=$4 AND open_guard=1")
            .bind(run_id).bind(run_id).bind(ordinal).bind(task_id).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_writer_mismatch",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_converts_the_command_outcome_statements() {
        for (sql, positions) in [(OUTCOME_EVENT_SQL, 3), (OUTCOME_TURN_INPUT_SQL, 3)] {
            let statement = sqlx::MySql::statement(sql);
            assert_eq!(statement.matches('?').count(), positions, "{sql}");
            assert!(!statement.contains('$'), "{statement}");
        }
    }

    #[test]
    fn a_command_outcome_names_its_own_resume() {
        assert_eq!(command_outcome_kind("service_call", "ServiceCallCancelled"), Some("ServiceCallCancelled"));
        assert_eq!(command_outcome_kind("external_signal", "ExternalSignalFailed"), Some("ExternalSignalFailed"));
        assert_eq!(command_outcome_kind("service_call", "ExternalSignalDelivered"), None);
        assert_eq!(command_outcome_kind("external_signal", "ServiceCallStarted"), None);
        assert_eq!(command_outcome_kind("timer", "TimerFired"), None);
        assert!(is_command_outcome("ServiceCallStarted") && !is_command_outcome("ExternalSignalRequested"));

        let call = json!({"resume_source_kind":"service_call","service_call_id":"call",
            "workflow_event_type":"ServiceCallCompleted","workflow_sequence":3});
        assert!(resumes_on_command_outcome(&call));
        assert!(command_outcome_matches(&call, &json!({"sequence":3,"service_call_id":"call"})));
        assert!(!command_outcome_matches(&call, &json!({"sequence":4,"service_call_id":"call"})));
        assert!(!command_outcome_matches(&call, &json!({"sequence":3,"service_call_id":"other"})));
        let signal = json!({"resume_source_kind":"external_signal","resume_source_id":"workflow-signal:run:2",
            "workflow_event_type":"ExternalSignalDelivered","workflow_sequence":2});
        assert!(command_outcome_matches(&signal, &json!({"sequence":2,"request_id":"workflow-signal:run:2"})));
        assert!(!command_outcome_matches(&signal, &json!({"sequence":2,"request_id":"workflow-signal:run:3"})));
        assert!(!resumes_on_command_outcome(&json!({"resume_source_kind":"timer"})));
    }
}
