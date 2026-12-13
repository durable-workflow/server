use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Result, refuse, transaction::Transaction, workflow_turns::OpenTurn};

pub(super) const READER_CAPABILITY: &str = "sdk_behavior_flags_reader";
/// Server #1784: advertised apart from the reader, so an SDK proposes a flag
/// only where the server accepts proposals.
pub(super) const AUTHORING_CAPABILITY: &str = "sdk_behavior_flags_authoring";
/// A proposal from a claim that was not made by the live acknowledged reader.
pub(super) const AUTHOR_NOT_READER: &str = "sdk_behavior_flags_reader_required";
pub(super) const ACTIVATED: &str = "SdkBehaviorFlagsActivated";
pub(super) const ORDINARY_CLAIM_REQUIRED: &str = "sdk_behavior_flags_require_workflow_claim";
pub(super) const PROPOSAL: &str = "sdk_behavior_flags";
pub(super) const INCOMPATIBILITY: &str = "sdk_behavior_flag_incompatibility";
pub(super) const UNSUPPORTED_FLAG: &str = "unsupported_sdk_behavior_flag";
const CLAIM_INCARNATION: &str = "_server_sdk_behavior_flag_claim_incarnation";
const REFUSALS: &str = "_server_sdk_behavior_flag_refusals";
pub(super) const EFFECTIVE: &str = "effective_sdk_behavior_flags";
pub(super) const CLAIM_EFFECTIVE: &str = "_server_effective_sdk_behavior_flags";
pub(super) const RECEIPT_ACTIVATION: &str = "sdk_behavior_flags_activation";

// Flag names are stable, opaque IDs within an SDK-owned namespace.
pub(super) fn ids(value: &Value) -> Option<BTreeSet<&str>> {
    let mut ids = BTreeSet::new();
    for value in value.as_array()? {
        let id = value.as_str()?;
        if id.is_empty() || id.trim() != id || !ids.insert(id) {
            return None;
        }
    }
    Some(ids)
}

pub(super) fn proposal(body: &Value, allowed: bool) -> Result<BTreeSet<&str>> {
    let Some(proposed) = body.get(PROPOSAL) else { return Ok(BTreeSet::new()) };
    if !allowed {
        return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flags_unavailable"));
    }
    ids(proposed).ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_sdk_behavior_flags"))
}

pub(super) fn has_additions(body: &Value) -> bool {
    body.get(PROPOSAL).and_then(ids).is_some_and(|flags| !flags.is_empty())
}

pub(super) fn carries_effective_flags(value: &Value) -> bool {
    value.as_array().is_some_and(|flags| !flags.is_empty())
}

fn claim_matches_reader(payload: &Value, token: &str) -> bool {
    payload[CLAIM_INCARNATION] == super::worker_sessions::incarnation_digest(token)
}

pub(super) fn snapshot_contains_activation(history: &Value) -> bool {
    history.as_array().is_some_and(|events| events_contain_activation(events))
}

pub(super) fn events_contain_activation(events: &[Value]) -> bool {
    events.iter().any(|event| event["event_type"] == ACTIVATED)
}

pub(super) fn reader_supported(manifest: &Value) -> bool {
    super::workflow_turns::supported(manifest) && super::workflow_turns::supports(manifest, READER_CAPABILITY)
}

struct Incompatibility<'a> {
    worker: &'a str,
    token: &'a str,
    flag: &'a str,
    turn: i64,
    attempt: i64,
}

fn incompatibility(body: &Value) -> Result<Incompatibility<'_>> {
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_sdk_behavior_flag_incompatibility");
    let input = &body[INCOMPATIBILITY];
    if body.get("failure").is_some() || !super::continuation::exact_fields(input, &["flag_id", "turn_sequence"]) {
        return Err(invalid());
    }
    let worker = super::text(body, "lease_owner")?;
    let token = body["registration_token"].as_str()
        .filter(|value| value.len() == 32 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .ok_or_else(invalid)?;
    let flag = input["flag_id"].as_str().filter(|id| !id.is_empty() && id.trim() == *id).ok_or_else(invalid)?;
    let turn = input["turn_sequence"].as_i64().filter(|turn| *turn > 0).ok_or_else(invalid)?;
    let attempt = body["workflow_task_attempt"].as_i64().filter(|attempt| *attempt > 0).ok_or_else(invalid)?;
    Ok(Incompatibility { worker, token, flag, turn, attempt })
}

store_methods! {
    pub(super) async fn flag_reader_may_claim(
        &self, connection: &mut DB::Connection, payload: &Value, worker: &str,
    ) -> Result<bool> {
        let Some(token) = self.workflow_reader_registration_token(connection, worker).await? else {
            return Ok(false);
        };
        Ok(payload[REFUSALS][worker]["incarnation"] != super::worker_sessions::incarnation_digest(&token))
    }

    /// Binds the claim to the reader's registration incarnation. A flagged
    /// claim always needs it; an unflagged claim by an acknowledged reader
    /// carries it too, because only that claim may propose a flag (#1784).
    pub(super) async fn bind_sdk_behavior_flag_reader(
        &self, connection: &mut DB::Connection, payload: &mut Value, worker: &str, effective: &BTreeSet<String>,
        acknowledged_reader: bool,
    ) -> Result<()> {
        payload.as_object_mut().expect("normalized workflow task payload").shift_remove(CLAIM_INCARNATION);
        if !effective.is_empty() || acknowledged_reader {
            let token = self.workflow_reader_registration_token(connection, worker).await?;
            // Without a live incarnation an unflagged claim stays unbound,
            // so it can't author; a flagged claim can't be delivered at all.
            match token {
                Some(token) => payload[CLAIM_INCARNATION] = json!(super::worker_sessions::incarnation_digest(&token)),
                None if !effective.is_empty() => return Err(refuse(StatusCode::CONFLICT, "worker_registration_lost_authority")),
                None => {}
            }
        }
        payload[CLAIM_EFFECTIVE] = json!(effective);
        Ok(())
    }

    pub(super) async fn sdk_flag_claim_reader_current(
        &self, connection: &mut DB::Connection, payload: &Value, worker: &str,
    ) -> Result<bool> {
        if !self.workflow_turn_mode.reads_sdk_behavior_flags() {
            return Ok(false);
        }
        let token = self.workflow_reader_registration_token(connection, worker).await?;
        Ok(token.is_some_and(|token| claim_matches_reader(payload, &token)))
    }

    pub(super) async fn release_unsupported_sdk_behavior_flag(&self, task_id: &str, body: Value) -> Result<Value> {
        use subtle::ConstantTimeEq;

        if !self.workflow_turn_mode.reads_sdk_behavior_flags() {
            return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flags_reader_not_negotiated"));
        }
        let report = incompatibility(&body)?;
        let lost = || refuse(StatusCode::CONFLICT, "worker_registration_lost_authority");
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        let token = self.workflow_reader_registration_token(&mut tx, report.worker).await?.ok_or_else(lost)?;
        if !bool::from(token.as_bytes().ct_eq(report.token.as_bytes())) {
            return Err(lost());
        }
        let run_id = DB::string(&task, "workflow_run_id")?;
        let incarnation = super::worker_sessions::incarnation_digest(&token);
        let mut payload = DB::document_row(&task, "payload")?;
        let released = json!({"incarnation":incarnation,"attempt":report.attempt,"flag_id":report.flag,"turn_sequence":report.turn});
        let response = json!({"task_id":task_id,"run_id":run_id,"workflow_task_attempt":report.attempt,
            "outcome":"released","recorded":true,"reason":UNSUPPORTED_FLAG});
        if DB::string(&task, "status")? == "ready" && report.attempt == DB::number(&task, "attempt_count")?
            && payload[REFUSALS][report.worker] == released
        {
            return Ok(response);
        }

        Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds).await?;
        if payload[CLAIM_INCARNATION] != incarnation {
            return Err(lost());
        }
        let effective = ids(&payload[CLAIM_EFFECTIVE]).unwrap_or_default();
        if payload[super::workflow_turns::CLAIM_ORDINAL].as_i64() != Some(report.turn) || !effective.contains(report.flag) {
            return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flag_incompatibility_mismatch"));
        }
        let run = Self::active_run(&mut tx, &run_id).await?;
        let mut tx = self.close_expired_run(tx, &run, &task, &body["workflow_task_attempt"]).await?;
        let fields = payload.as_object_mut().expect("normalized workflow task payload");
        let refusals = fields.entry(REFUSALS).or_insert_with(|| json!({}));
        refusals.as_object_mut().ok_or_else(|| refuse(StatusCode::CONFLICT, "invalid_sdk_behavior_flag_refusals"))?
            .insert(report.worker.to_owned(), released);
        Self::release_workflow_reader_lease(&mut tx, task_id, &run_id, &payload, UNSUPPORTED_FLAG).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(response)
    }

    pub(super) async fn record_sdk_behavior_flag_activation(
        tx: &mut Transaction<'_, DB>, run_id: &str, sequence: i64,
    ) -> std::result::Result<(), sqlx::Error> {
        Self::query("INSERT INTO dw_sdk_behavior_flag_activations(workflow_run_id,history_sequence) VALUES ($1,$2)")
            .bind(run_id).bind(sequence).execute(&mut **tx).await?;
        Ok(())
    }

    pub(super) async fn has_sdk_behavior_activation_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<bool> {
        Ok(Self::query("SELECT 1 FROM dw_sdk_behavior_flag_activations
            WHERE workflow_run_id=$1 AND history_sequence<=$2 LIMIT 1")
            .bind(run_id).bind(cutoff)
            .fetch_optional(connection).await?.is_some())
    }

    pub(super) async fn effective_sdk_behavior_flags(
        tx: &mut Transaction<'_, DB>, run_id: &str, turn: &OpenTurn,
    ) -> Result<BTreeSet<String>> {
        let rows = Self::query("SELECT e.sequence,e.payload FROM dw_sdk_behavior_flag_activations a
            INNER JOIN workflow_history_events e ON e.workflow_run_id=a.workflow_run_id AND e.sequence=a.history_sequence
            WHERE a.workflow_run_id=$1 AND a.history_sequence<=$2 ORDER BY a.history_sequence")
            .bind(run_id).bind(turn.history_start_sequence)
            .fetch_all(&mut **tx).await?;
        let invalid = || refuse(StatusCode::CONFLICT, "invalid_sdk_behavior_flags_history");
        let mut effective = BTreeSet::new();
        for row in rows {
            let payload = DB::document_row(&row, "payload")?;
            if payload["schema_version"] != 1
                || payload["effective_history_sequence"] != DB::number(&row, "sequence")?
                || !payload["turn_sequence"].as_i64().is_some_and(|ordinal| (1..turn.turn_sequence).contains(&ordinal))
            {
                return Err(invalid());
            }
            let added = ids(&payload["added_sdk_behavior_flags"]).filter(|flags| !flags.is_empty()).ok_or_else(invalid)?;
            for flag in added {
                if !effective.insert(flag.to_owned()) {
                    return Err(invalid());
                }
            }
        }
        Ok(effective)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bound_claim_matches_its_reader_incarnation() {
        let reader = "original-registration";
        let digest = super::super::worker_sessions::incarnation_digest(reader);
        let payload = json!({CLAIM_INCARNATION: digest});
        assert!(claim_matches_reader(&payload, reader));
        assert!(!claim_matches_reader(&payload, "replacement-registration"));
        assert!(!claim_matches_reader(&json!({}), reader));
    }
}
