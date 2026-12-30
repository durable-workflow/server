//! Which signals, queries and updates a run takes.
//!
//! A start copies the current worker registration's command contract into
//! `WorkflowStarted`. From the run's first accepted workflow task completion,
//! the declaration of the worker that completed the last task counts instead
//! (Server #2301): that's the code the run runs on. So a run whose first worker
//! forgot a signal takes it once a worker that declares it has completed a task,
//! and a run that started before any worker had registered learns here what it
//! takes (Server #962). A claimed task that is abandoned changes nothing.
//!
//! The binding is server-side admission state in `dw_run_command_contracts`,
//! not history, so replay is unchanged. A worker that declares nothing for the
//! type leaves the run's declaration as it is. If the run has none yet, its
//! updates are unknown from then on instead of waiting for a contract that never
//! comes. A run that started without a declaration goes on taking signals and
//! queries that nobody has declared.
//!
//! Until a run without a captured contract binds one, its updates are refused
//! with the retryable `contract_pending` (HTTP 409), and nothing is recorded.
use super::{Result, refuse, store::now, transaction::Transaction};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

/// The retryable refusal for an update before the run's contract is bound.
pub(super) const PENDING: &str = "contract_pending";

/// `WorkflowStarted` fields a worker declaration supplies.
const FIELDS: [(&str, &str); 7] = [
    ("signals", "declared_signals"),
    ("signal_contracts", "declared_signal_contracts"),
    ("queries", "declared_queries"),
    ("query_contracts", "declared_query_contracts"),
    ("updates", "declared_updates"),
    ("update_contracts", "declared_update_contracts"),
    ("update_validators", "declared_update_validators"),
];

/// Whether a start payload captured an update contract. An empty list is
/// a captured contract that declares no updates.
pub(super) fn captured(started: &Value) -> bool {
    started
        .get("declared_updates")
        .is_some_and(|value| value.is_array() || value.is_object())
}

/// The start-payload fields for a worker's registered declaration of
/// `workflow_type`, with the defaults `WorkflowStartService` gives an
/// external worker's contract, which make it a complete durable contract.
/// `None` for a missing or malformed declaration.
pub(super) fn started_fields(workflow_type: &str, declaration: Option<&Value>) -> Option<Map<String, Value>> {
    // Older development registrations may predate validation. Never turn a
    // malformed entry into authoritative empties.
    let contract = super::worker_contracts::declaration(declaration?).ok()?;
    let mut fields = Map::new();
    for (source, target) in FIELDS {
        if let Some(value) = contract.get(source) {
            fields.insert(target.into(), value.clone());
        }
    }
    fields.insert("declared_entry_method".into(), json!("handle"));
    fields.insert("declared_entry_mode".into(), json!("canonical"));
    fields.insert("declared_entry_declaring_class".into(), json!(format!("external:{workflow_type}")));
    Some(fields)
}

/// The start payload with the declaration that counts: the bound one as a
/// whole, or else the start's.
pub(super) fn effective(started: &Value, bound: Option<&Value>) -> Value {
    let mut contract = started.clone();
    if let (Some(fields), Some(bound)) = (contract.as_object_mut(), bound.and_then(Value::as_object)) {
        for (_, field) in FIELDS {
            fields.remove(field);
        }
        fields.extend(bound.clone());
    }
    contract
}

store_methods! {
    /// The run's bound contract fields, if it has bound one.
    pub(super) async fn bound_contract(connection: &mut DB::Connection, run_id: &str) -> Result<Option<Value>> {
        let Some(row) = Self::query("SELECT contract FROM dw_run_command_contracts WHERE workflow_run_id=$1")
            .bind(run_id)
            .fetch_optional(&mut *connection)
            .await?
        else {
            return Ok(None);
        };
        serde_json::from_str::<Value>(&DB::string(&row, "contract")?)
            .map(|contract| Some(contract).filter(|contract| !contract.is_null()))
            .map_err(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_bound_command_contract"))
    }

    /// Records the completing worker's declaration for the run, inside the
    /// transaction that accepts the completion. The caller holds the run's
    /// transition, so no concurrent completion of the run can bind first.
    pub(super) async fn bind_worker_contract(tx: &mut Transaction<'_, DB>, task: &DB::Row) -> Result<()> {
        let run_id = DB::string(task, "workflow_run_id")?;
        let worker_id = DB::optional_string(task, "lease_owner")?;
        // Most completions stop at this read: the same registration as before.
        if Self::query("SELECT c.workflow_run_id FROM dw_run_command_contracts c JOIN dw_worker_registration_incarnations i ON i.namespace=c.namespace AND i.worker_id=c.worker_id AND i.status='active' WHERE c.workflow_run_id=$1 AND c.worker_id=$2 AND i.created_at<c.bound_at")
            .bind(&run_id).bind(worker_id.as_deref()).fetch_optional(&mut **tx).await?.is_some()
        {
            return Ok(());
        }
        let run = Self::query("SELECT namespace,workflow_type FROM workflow_runs WHERE id=$1")
            .bind(&run_id)
            .fetch_one(&mut **tx)
            .await?;
        let namespace = DB::optional_string(&run, "namespace")?.unwrap_or_default();
        let workflow_type = DB::string(&run, "workflow_type")?;
        let declared = match worker_id.as_deref() {
            Some(worker) => Self::query("SELECT workflow_command_contracts FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
                .bind(namespace.as_str())
                .bind(worker)
                .fetch_optional(&mut **tx)
                .await?
                .map(|row| DB::optional_document_row(&row, "workflow_command_contracts"))
                .transpose()?
                .flatten()
                .and_then(|contracts| started_fields(&workflow_type, contracts.get(&workflow_type))),
            None => None,
        };
        let last = Self::query("SELECT worker_id FROM dw_run_command_contracts WHERE workflow_run_id=$1")
            .bind(&run_id).fetch_optional(&mut **tx).await?;
        let started = Self::started_payload(&mut **tx, &run_id).await?;
        let counts = Self::run_contract(&mut **tx, &run_id, &started).await?;
        let changed = declared.map(Value::Object).filter(|declared| effective(&started, Some(declared)) != counts);
        let contract = match changed {
            Some(declared) => declared,
            None if !captured(&counts) => json!({"declared_updates": []}),
            // The start's declaration goes on counting.
            None if last.is_none() => Value::Null,
            None => {
                // Only the worker's own new registration is worth a write: it
                // saves the next look.
                Self::query("UPDATE dw_run_command_contracts SET bound_at=$1 WHERE workflow_run_id=$2 AND worker_id=$3")
                    .bind(DB::bind_time(now())).bind(&run_id).bind(worker_id.as_deref()).execute(&mut **tx).await?;
                return Ok(());
            }
        };
        let sql = if last.is_some() {
            "UPDATE dw_run_command_contracts SET contract=$1,worker_id=$2,workflow_task_id=$3,bound_at=$4 WHERE workflow_run_id=$5"
        } else {
            "INSERT INTO dw_run_command_contracts(contract,worker_id,workflow_task_id,bound_at,workflow_run_id,namespace,workflow_type) VALUES ($1,$2,$3,$4,$5,$6,$7)"
        };
        let query = Self::query(sql)
            .bind(contract.to_string())
            .bind(worker_id.as_deref())
            .bind(DB::string(task, "id")?)
            .bind(DB::bind_time(now()))
            .bind(&run_id);
        let query = if last.is_some() { query } else { query.bind(namespace.as_str()).bind(workflow_type.as_str()) };
        query.execute(&mut **tx).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_captured_empty_list_is_a_captured_contract() {
        assert!(captured(&json!({"declared_updates":[]})));
        assert!(captured(&json!({"declared_updates":{"0":"set"}})));
        assert!(!captured(&json!({})));
        assert!(!captured(&json!({"declared_updates":null})));
        assert!(!captured(&Value::Null));
    }

    #[test]
    fn the_bound_declaration_replaces_the_starts_as_a_whole() {
        let bound = Value::Object(started_fields("noted", Some(&json!({"updates":["set_note"],"queries":["state"]}))).unwrap());
        assert_eq!(bound["declared_updates"], json!(["set_note"]));
        assert_eq!(bound["declared_entry_declaring_class"], "external:noted");
        let started = json!({"workflow_type":"noted","declared_updates":["old"],"declared_signals":["old"],"declared_update_validators":["old"]});
        let contract = effective(&started, Some(&bound));
        assert_eq!((&contract["declared_updates"], &contract["declared_queries"], &contract["declared_signals"], &contract["workflow_type"]),
            (&json!(["set_note"]), &json!(["state"]), &json!([]), &json!("noted")));
        // This worker doesn't say which updates have a validator.
        assert!(contract.get("declared_update_validators").is_none());
        assert_eq!(effective(&started, None), started);
        // Without the contracts of its handlers, it isn't a durable one.
        assert!(!super::super::update_validation::durable_contract(&bound));
        let whole = json!({"updates":["set_note"],"update_contracts":[{"name":"set_note","parameters":[]}]});
        assert!(super::super::update_validation::durable_contract(&Value::Object(started_fields("noted", Some(&whole)).unwrap())));
    }

    #[test]
    fn a_missing_or_malformed_declaration_declares_nothing() {
        assert!(started_fields("noted", None).is_none());
        assert!(started_fields("noted", Some(&json!({"updates":"set"}))).is_none());
    }
}
