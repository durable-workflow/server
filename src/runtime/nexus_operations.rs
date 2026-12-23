//! The service calls one workflow, or one of its runs, made: newest first.
//! Neither route checks that the workflow or run exists.
use super::{Result, validation::{self, Rule, object}};
use serde_json::{Map, Value, json};

/// `config('server.limits.max_nexus_operations_per_caller')`. Native refuses
/// any other DW_MAX_NEXUS_OPERATIONS_PER_CALLER at startup.
const CALLER_LIMIT: i64 = 200;

/// How many calls the `limit` parameter asks for.
pub(crate) fn list_limit(requested: Option<&str>) -> Result<i64> {
    const RULES: &validation::Rules = &[("limit", &[Rule::Nullable, Rule::Integer, Rule::Min(1), Rule::Max(CALLER_LIMIT)])];
    let query = validation::query_fields(requested.map(|text| ("limit", text)), RULES);
    validation::validate(&query, RULES)?;
    Ok(query["limit"].as_i64().unwrap_or(CALLER_LIMIT))
}

/// `metadataString`: a trimmed, non-empty string field of the metadata.
fn metadata_string(metadata: &Value, key: &str) -> Value {
    metadata.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map_or(Value::Null, |text| json!(text))
}

/// The `service_call_attempts` of the call's metadata, else of its outcome
/// metadata.
fn attempts(metadata: &Value, outcome_metadata: &Value) -> Vec<Value> {
    [metadata, outcome_metadata].iter()
        .find_map(|container| container["service_call_attempts"].as_array())
        .cloned().unwrap_or_default()
}

store_methods! {
    /// The caller rows and the resolved limit, newest first.
    pub(crate) async fn nexus_operations(&self, workflow_id: &str, run_id: Option<&str>, limit: i64) -> Result<Vec<Value>> {
        let rows = match run_id {
            Some(run_id) => Self::query("SELECT * FROM workflow_service_calls WHERE caller_namespace=$1 AND caller_workflow_instance_id=$2 AND caller_workflow_run_id=$3 ORDER BY accepted_at DESC,created_at DESC LIMIT $4")
                .bind(self.namespace.as_ref()).bind(workflow_id).bind(run_id).bind(limit).fetch_all(&self.pool).await?,
            None => Self::query("SELECT * FROM workflow_service_calls WHERE caller_namespace=$1 AND caller_workflow_instance_id=$2 ORDER BY accepted_at DESC,created_at DESC LIMIT $3")
                .bind(self.namespace.as_ref()).bind(workflow_id).bind(limit).fetch_all(&self.pool).await?,
        };
        let iso = |row: &DB::Row, field: &str| -> Result<Value> {
            // Seconds and a numeric offset.
            Ok(DB::optional_instant(row, field)?
                .map_or(Value::Null, |at| json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false))))
        };
        let mut calls = Vec::with_capacity(rows.len());
        for row in &rows {
            let text = |field: &str| -> Result<Value> { Ok(DB::optional_string(row, field)?.map_or(Value::Null, Value::from)) };
            let document = |field: &str| -> Result<Value> { Ok(DB::optional_document_row(row, field)?.map(object).unwrap_or(Value::Null)) };
            let metadata = document("metadata")?;
            let outcome_metadata = document("outcome_metadata")?;
            let attempts = attempts(&metadata, &outcome_metadata);
            let mut call = Map::new();
            for (name, value) in [
                ("service_call_id", text("id")?),
                ("caller_namespace", text("caller_namespace")?),
                ("caller_workflow_instance_id", text("caller_workflow_instance_id")?),
                ("caller_workflow_run_id", text("caller_workflow_run_id")?),
                ("target_namespace", text("target_namespace")?),
                ("endpoint_name", text("endpoint_name")?),
                ("service_name", text("service_name")?),
                ("operation_name", text("operation_name")?),
                ("operation_mode", text("operation_mode")?),
                ("status", text("status")?),
                ("outcome", text("outcome")?),
                ("outcome_category", text("outcome_category")?),
                ("outcome_reason", text("outcome_reason")?),
                ("outcome_message", text("outcome_message")?),
                ("service_error_type", metadata_string(&outcome_metadata, "service_error_type")),
                ("caller_observed_error_type", metadata_string(&outcome_metadata, "caller_observed_error_type")),
                ("typed_error_message", metadata_string(&outcome_metadata, "typed_error_message")),
                ("outcome_metadata", outcome_metadata),
                ("resolved_binding_kind", text("resolved_binding_kind")?),
                ("resolved_target_reference", text("resolved_target_reference")?),
                ("linked_workflow_instance_id", text("linked_workflow_instance_id")?),
                ("linked_workflow_run_id", text("linked_workflow_run_id")?),
                ("linked_workflow_update_id", text("linked_workflow_update_id")?),
                ("idempotency_key", text("idempotency_key")?),
                ("retry_policy", document("retry_policy")?),
                ("retry_attempt_count", json!(attempts.len())),
                ("service_call_attempts", Value::Array(attempts)),
                ("failure_message", text("failure_message")?),
                ("caller_principal_subject", text("caller_principal_subject")?),
                ("caller_principal_method", text("caller_principal_method")?),
                ("accepted_at", iso(row, "accepted_at")?),
                ("started_at", iso(row, "started_at")?),
                ("completed_at", iso(row, "completed_at")?),
                ("failed_at", iso(row, "failed_at")?),
                ("cancelled_at", iso(row, "cancelled_at")?),
            ] {
                call.insert(name.into(), value);
            }
            calls.push(Value::Object(call));
        }
        Ok(calls)
    }
}

/// The response body.
pub(crate) fn listing(workflow_id: &str, run_id: Option<&str>, namespace: &str, limit: i64, calls: Vec<Value>) -> Value {
    let mut body = Map::new();
    body.insert("workflow_id".into(), json!(workflow_id));
    if let Some(run_id) = run_id {
        body.insert("workflow_run_id".into(), json!(run_id));
    }
    body.insert("caller_namespace".into(), json!(namespace));
    body.insert("count".into(), json!(calls.len()));
    body.insert("limit".into(), json!(limit));
    body.insert("nexus_operations".into(), Value::Array(calls));
    Value::Object(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_a_whole_number_in_range() {
        for (requested, limit) in [(None, 200), (Some(""), 200), (Some("5"), 5), (Some(" 7 "), 7), (Some("200"), 200)] {
            assert_eq!(list_limit(requested).unwrap(), limit, "{requested:?}");
        }
        for requested in ["abc", "0", "-3", "2.7", "1e2", "201"] {
            assert!(list_limit(Some(requested)).is_err(), "{requested}");
        }
    }

    #[test]
    fn metadata_is_read_from_the_call() {
        assert_eq!(metadata_string(&json!({"service_error_type": "  x "}), "service_error_type"), json!("x"));
        assert_eq!(metadata_string(&json!({"service_error_type": " "}), "service_error_type"), Value::Null);
        assert_eq!(attempts(&json!({"service_call_attempts": [{"n": 1}]}), &json!({})), vec![json!({"n": 1})]);
        assert_eq!(attempts(&json!({}), &json!({"service_call_attempts": [{"n": 2}]})), vec![json!({"n": 2})]);
    }
}
