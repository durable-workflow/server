use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde_json::Value;

use super::{Result, refuse, transaction::Transaction, workflow_turns::OpenTurn};

pub(super) const READER_CAPABILITY: &str = "sdk_behavior_flags_reader";
pub(super) const ACTIVATED: &str = "SdkBehaviorFlagsActivated";
pub(super) const ORDINARY_CLAIM_REQUIRED: &str = "sdk_behavior_flags_require_workflow_claim";
pub(super) const PROPOSAL: &str = "sdk_behavior_flags";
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

pub(super) fn snapshot_contains_activation(history: &Value) -> bool {
    history.as_array().is_some_and(|events| events_contain_activation(events))
}

pub(super) fn events_contain_activation(events: &[Value]) -> bool {
    events.iter().any(|event| event["event_type"] == ACTIVATED)
}

pub(super) fn reader_supported(manifest: &Value) -> bool {
    super::workflow_turns::supported(manifest) && super::workflow_turns::supports(manifest, READER_CAPABILITY)
}

store_methods! {
    pub(super) async fn has_sdk_behavior_activation_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> Result<bool> {
        Ok(Self::query("SELECT 1 FROM workflow_history_events
            WHERE workflow_run_id=$1 AND event_type=$2 AND sequence<=$3 LIMIT 1")
            .bind(run_id).bind(ACTIVATED).bind(cutoff)
            .fetch_optional(connection).await?.is_some())
    }

    pub(super) async fn effective_sdk_behavior_flags(
        tx: &mut Transaction<'_, DB>, run_id: &str, turn: &OpenTurn,
    ) -> Result<BTreeSet<String>> {
        let rows = Self::query("SELECT sequence,payload FROM workflow_history_events
            WHERE workflow_run_id=$1 AND event_type=$2 AND sequence<=$3 ORDER BY sequence")
            .bind(run_id).bind(ACTIVATED).bind(turn.history_start_sequence)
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
