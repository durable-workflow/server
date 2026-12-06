//! A bounded caller origin for Native's negotiated workflow poll.

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

pub(super) const FIELD: &str = "observability_context";
pub(super) const POLL_HEADER: &str = "x-durable-workflow-observability-context";
const SCHEMA: &str = "durable-workflow.trace-context";
const MAX_CONTEXT_BYTES: usize = 4096;

pub(super) fn capability() -> Value {
    json!({"supported": true, "schema": SCHEMA, "version": 1,
        "max_context_bytes": MAX_CONTEXT_BYTES, "carrier_fields": ["traceparent"],
        "operations": ["start"], "claim_types": ["workflow"], "poll_header": POLL_HEADER,
        "poll_header_value": "1", "registration_token_required": true})
}

pub(super) fn take(body: &mut Value) -> Option<Value> {
    body.as_object_mut()?.remove(FIELD)
}

pub(super) fn poll_registration(headers: &HeaderMap, body: &Value) -> Option<String> {
    let mut requested = headers.get_all(POLL_HEADER).iter();
    if requested.next()?.as_bytes() != b"1" || requested.next().is_some() {
        return None;
    }
    let token = body["registration_token"].as_str()?;
    (token.len() == 32 && token.as_bytes().iter().all(lower_hex)).then(|| token.to_owned())
}

pub(super) struct WorkflowLease<'a> {
    pub(super) task_id: &'a str,
    pub(super) run_id: &'a str,
    pub(super) owner: &'a str,
    pub(super) attempt: i64,
    pub(super) expires_at: DateTime<Utc>,
}

impl<'a> WorkflowLease<'a> {
    pub(super) fn from_answer(answer: &'a Value) -> Option<Self> {
        let task = &answer["task"];
        if answer["poll_status"] != "leased" || task["task_kind"] != "workflow" {
            return None;
        }
        Some(Self {
            task_id: task["task_id"].as_str()?,
            run_id: task["run_id"].as_str()?,
            owner: task["lease_owner"].as_str()?,
            attempt: task["workflow_task_attempt"].as_i64()?,
            expires_at: DateTime::parse_from_rfc3339(task["lease_expires_at"].as_str()?).ok()?.to_utc(),
        })
    }
}

fn lower_hex(byte: &u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)
}

/// V00 is the only supported syntax. A nonzero trace and parent ID are required.
pub(super) fn valid_parent(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 55
        && bytes.starts_with(b"00-")
        && bytes[35] == b'-'
        && bytes[52] == b'-'
        && [&bytes[3..35], &bytes[36..52], &bytes[53..]].iter().all(|field| field.iter().all(lower_hex))
        && bytes[3..35].iter().any(|byte| *byte != b'0')
        && bytes[36..52].iter().any(|byte| *byte != b'0')
}

pub(super) fn parent(context: &Value) -> Option<&str> {
    let fields = context.as_object()?;
    if fields.len() != 3 || context["schema"] != SCHEMA || context["version"].as_u64() != Some(1) {
        return None;
    }
    let carrier = context["carrier"].as_object()?;
    // Bound each string before encoding the complete envelope. The optional
    // standard fields may arrive from existing producers and are discarded.
    if !carrier.iter().all(|(key, value)| {
        let limit = match key.as_str() {
            "traceparent" => 55,
            "tracestate" => 512,
            "baggage" => 2048,
            _ => return false,
        };
        value.as_str().is_some_and(|text| text.len() <= limit)
    }) || serde_json::to_vec(context).ok()?.len() > MAX_CONTEXT_BYTES {
        return None;
    }
    carrier.get("traceparent")?.as_str().filter(|parent| valid_parent(parent))
}

pub(super) fn envelope(parent: &str) -> Value {
    json!({"schema": SCHEMA, "version": 1, "carrier": {"traceparent": parent}})
}

store_methods! {
    pub(super) async fn trace_parent_for_lease(&self, lease: &WorkflowLease<'_>, registration: &str) -> super::Result<Option<String>> {
        let row = Self::query("SELECT o.trace_parent,t.lease_expires_at FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id AND r.namespace=t.namespace JOIN dw_run_trace_origins o ON o.workflow_run_id=r.id WHERE t.namespace=$1 AND t.id=$2 AND r.id=$3 AND t.lease_owner=$4 AND t.attempt_count=$5 AND t.status='leased' AND t.task_type='workflow' AND EXISTS (SELECT 1 FROM dw_worker_registration_incarnations w WHERE w.namespace=t.namespace AND w.worker_id=t.lease_owner AND w.token=$6 AND w.status='active')")
            .bind(self.namespace.as_ref()).bind(lease.task_id).bind(lease.run_id).bind(lease.owner)
            .bind(lease.attempt).bind(registration).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(None); };
        let expires = DB::optional_instant(&row, "lease_expires_at")?;
        if expires != Some(lease.expires_at) || lease.expires_at <= super::store::now() {
            return Ok(None);
        }
        Ok(DB::optional_string(&row, "trace_parent")?.filter(|value| valid_parent(value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn accepts_only_a_bounded_trace_parent() {
        let mut context = envelope(PARENT);
        context["carrier"]["tracestate"] = json!("member=opaque");
        context["carrier"]["baggage"] = json!("private=value");
        assert_eq!(parent(&context).map(envelope), Some(envelope(PARENT)));
        for invalid in [
            PARENT.replace("4bf", "4BF"),
            PARENT.replacen("00-", "ff-", 1),
            PARENT.replace("4bf92f3577b34da6a3ce929d0e0e4736", &"0".repeat(32)),
            PARENT.replace("00f067aa0ba902b7", &"0".repeat(16)),
            format!("{PARENT}-extra"),
        ] {
            assert!(parent(&envelope(&invalid)).is_none());
        }
        context["carrier"]["baggage"] = json!("\n".repeat(2048));
        assert!(parent(&context).is_none());
        context["carrier"]["baggage"] = json!("ok");
        context["carrier"]["extra"] = json!("ignored by business handling");
        assert!(parent(&context).is_none());
    }
}
