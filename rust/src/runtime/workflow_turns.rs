use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

use super::{Result, backend::Backend, refuse, store::Store, transaction::Transaction};

pub(super) const ENROLLMENT: &str = "_server_workflow_turn_enrollment";
pub(super) const CLAIM_ORDINAL: &str = "_server_workflow_turn_ordinal";
pub(super) const CLAIM_SNAPSHOT: &str = "_server_workflow_turn_history_snapshot";
pub(super) const CLAIM_CURSOR_KEY: &str = "_server_workflow_turn_history_cursor_key";
pub(super) const CAPABILITY: &str = "workflow_task_turns";
pub(super) const PROTOCOL_MINOR: u8 = 24;
pub(super) const PROTOCOL_VERSION: &str = "1.24";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Disabled,
    #[cfg(debug_assertions)]
    Fixture,
    #[cfg(debug_assertions)]
    Negotiated,
}

impl Mode {
    pub(super) fn records(self) -> bool {
        self != Self::Disabled
    }

    pub(super) fn negotiates(self) -> bool {
        #[cfg(debug_assertions)]
        { self == Self::Negotiated }
        #[cfg(not(debug_assertions))]
        { false }
    }
}

pub(super) fn supported(manifest: &Value) -> bool {
    manifest[CAPABILITY]["supported"] == true
        && manifest[CAPABILITY]["minimum_protocol_version"] == PROTOCOL_VERSION
}

pub(super) fn descriptor() -> Value {
    json!({"supported":true,"minimum_protocol_version":PROTOCOL_VERSION})
}

pub(super) enum Claim {
    Legacy,
    Open(OpenTurn),
    OtherWriter,
}

#[derive(Serialize)]
pub(super) struct OpenTurn {
    pub(super) turn_sequence: i64,
    history_start_sequence: i64,
    history_end_sequence: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct InputApplication {
    history_sequence: i64,
    turn_sequence: i64,
}

impl InputApplication {
    fn from_row<DB: Backend>(row: &DB::Row) -> Result<Self> {
        Ok(Self {
            history_sequence: DB::number(row, "history_sequence")?,
            turn_sequence: DB::number(row, "turn_sequence")?,
        })
    }
}

pub(super) struct ExportProjection {
    pub(super) turns: Vec<OpenTurn>,
    pub(super) inputs: Vec<InputApplication>,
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
        }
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
    #[cfg(debug_assertions)]
    pub(super) fn with_workflow_turn_mode(&self, mode: Mode) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.workflow_turn_mode = mode;
        store
    }

    /// Use the same transition as the lease. The start cut belongs to the
    /// first attempt, and later claims of the same open turn keep it.
    pub(super) async fn record_workflow_turn_claim(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task_id: &str,
        enrolled_at_start: bool,
    ) -> Result<Claim> {
        let run_id = DB::string(run, "id")?;
        let latest = Self::query("SELECT turn_sequence,history_start_sequence,writing_task_id FROM dw_workflow_turns WHERE workflow_run_id=$1 ORDER BY turn_sequence DESC LIMIT 1")
            .bind(&run_id).fetch_optional(&mut **tx).await?;
        let ordinal = match latest {
            None if !enrolled_at_start => return Ok(Claim::Legacy),
            None => 1,
            Some(row) => {
                let ordinal = DB::number(&row, "turn_sequence")?;
                if let Some(writer) = DB::optional_string(&row, "writing_task_id")? {
                    return Ok(if writer == task_id {
                        Claim::Open(OpenTurn::new(
                            ordinal,
                            DB::number(&row, "history_start_sequence")?,
                        ))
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
        Self::query("INSERT INTO dw_workflow_turns(workflow_run_id,turn_sequence,history_start_sequence,writing_task_id,open_guard) VALUES ($1,$2,$3,$4,1)")
            .bind(&run_id).bind(ordinal).bind(cut).bind(task_id).execute(&mut **tx).await?;
        Ok(Claim::Open(OpenTurn::new(ordinal, cut)))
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
        let turn_rows = Self::query("SELECT turn_sequence,history_start_sequence,history_end_sequence
            FROM dw_workflow_turns WHERE workflow_run_id=$1 ORDER BY turn_sequence")
            .bind(run_id).fetch_all(&mut *connection).await?;
        let turns = turn_rows.iter().map(|row| Ok(OpenTurn {
            turn_sequence: DB::number(row, "turn_sequence")?,
            history_start_sequence: DB::number(row, "history_start_sequence")?,
            history_end_sequence: DB::optional_number(row, "history_end_sequence")?,
        })).collect::<Result<_>>()?;
        let input_rows = Self::query("SELECT history_sequence,turn_sequence FROM dw_workflow_turn_inputs
            WHERE workflow_run_id=$1 ORDER BY history_sequence")
            .bind(run_id).fetch_all(connection).await?;
        let inputs = input_rows.iter().map(InputApplication::from_row::<DB>).collect::<Result<_>>()?;
        Ok(ExportProjection { turns, inputs })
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

    /// The continuation names the timer whose durable outcome it applies.
    /// Receipt-ordered waits resolve later with their own application event.
    pub(super) async fn record_workflow_turn_timer(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        timer_id: &str,
    ) -> Result<()> {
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
            return Ok(());
        }
        if let Some(applied) = DB::optional_number(event, "turn_sequence")? {
            return if applied <= ordinal {
                Ok(())
            } else {
                Err(refuse(
                    StatusCode::CONFLICT,
                    "workflow_turn_timer_outcome_mismatch",
                ))
            };
        }
        let event_id = DB::string(event, "id")?;
        Self::insert_workflow_turn_input(tx, run_id, ordinal, task_id, &event_id, Some("TimerFired")).await
    }

    pub(super) async fn record_workflow_turn_activity(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        activity_id: &str,
    ) -> Result<()> {
        let mismatch = || refuse(StatusCode::CONFLICT, "workflow_turn_activity_outcome_mismatch");
        let event = Self::query(DB::ACTIVITY_RESULT_EVENT_SQL)
            .bind(run_id).bind(activity_id).bind(activity_id)
            .fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
        let payload = DB::document_row(&event, "payload")?;
        if payload.get("parallel_group_id").is_some() {
            // A group wakeup can be coalesced and can represent several member outcomes.
            return Ok(());
        }
        let event_type = DB::string(&event, "event_type")?;
        if !matches!(event_type.as_str(), "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut") {
            return Err(mismatch());
        }
        let applied = Self::query("SELECT turn_sequence FROM dw_workflow_turn_inputs WHERE workflow_run_id=$1 AND history_sequence=$2")
            .bind(run_id).bind(DB::number(&event, "sequence")?)
            .fetch_optional(&mut **tx).await?;
        if let Some(row) = applied {
            return if DB::number(&row, "turn_sequence")? <= ordinal { Ok(()) } else { Err(mismatch()) };
        }
        let event_id = DB::string(&event, "id")?;
        Self::insert_workflow_turn_input(tx, run_id, ordinal, task_id, &event_id, Some(&event_type)).await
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
