//! A bounded caller origin for Native's negotiated workflow poll.

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::worker_sessions::incarnation_digest;

pub(super) const FIELD: &str = "observability_context";
pub(super) const ACTIVITY_GRANT: &str = "trace_incarnation_digest";
pub(super) const LINKS_FIELD: &str = "observability_links";
pub(super) const POLL_HEADER: &str = "x-durable-workflow-observability-context";
const SCHEMA: &str = "durable-workflow.trace-context";
const LINKS_SCHEMA: &str = "durable-workflow.trace-links";
const MAX_CONTEXT_BYTES: usize = 4096;
const MAX_LINKS: usize = 32;
const MAX_LINKS_BYTES: usize = 4096;

pub(super) fn capability() -> Value {
    json!({"supported": true, "schema": SCHEMA, "version": 1,
        "max_context_bytes": MAX_CONTEXT_BYTES, "carrier_fields": ["traceparent"],
        "operations": ["start", "signal", "update", "cancel"], "claim_types": ["workflow", "activity"], "poll_header": POLL_HEADER,
        "links_schema": LINKS_SCHEMA, "link_kinds": ["command"], "max_links": MAX_LINKS, "max_links_bytes": MAX_LINKS_BYTES,
        "poll_header_value": "1", "registration_token_required": true})
}

pub(super) fn take(body: &mut Value) -> Option<Value> {
    body.as_object_mut()?.remove(FIELD)
}

pub(super) fn poll_registration<'a>(headers: &HeaderMap, body: &'a Value) -> Option<&'a str> {
    let mut requested = headers.get_all(POLL_HEADER).iter();
    if requested.next()?.as_bytes() != b"1" || requested.next().is_some() {
        return None;
    }
    let token = body["registration_token"].as_str()?;
    (token.len() == 32 && token.as_bytes().iter().all(lower_hex)).then_some(token)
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

pub(super) fn granting_incarnation_digest(
    fence: Option<&super::worker_poll_fence::WorkerPollFence>, registration: Option<&str>,
) -> Option<String> {
    let registration = registration?;
    fence?.owns_incarnation(registration).then(|| incarnation_digest(registration))
}

/// One link for each `(command, trace parent)`, as many as the advertised
/// limits allow.
pub(super) fn command_links(lease: &WorkflowLease<'_>, namespace: &str, commands: &[(String, String)]) -> Value {
    let links = |commands: &[(String, String)]| json!({"schema": LINKS_SCHEMA, "version": 1, "task_id": lease.task_id, "run_id": lease.run_id,
        "namespace": namespace, "links": commands.iter()
            .map(|(command, parent)| json!({"kind": "command", "command_id": command, "context": envelope(parent)})).collect::<Vec<_>>()});
    let mut commands = &commands[..commands.len().min(MAX_LINKS)];
    while commands.len() > 1 && links(commands).to_string().len() > MAX_LINKS_BYTES {
        commands = &commands[..commands.len() - 1];
    }
    links(commands)
}

pub(super) fn pending_cancellation_command(cancellation: &Value) -> Option<&str> {
    cancellation["request_id"].as_str().filter(|_| cancellation["delivered_at"].is_null())
}

store_methods! {
    pub(super) async fn retain_command_trace(tx: &mut super::transaction::Transaction<'_, DB>, command_id: &str, parent: &str) -> super::Result<()> {
        Self::query("INSERT INTO dw_command_trace_parents(command_id,trace_parent) VALUES ($1,$2)")
            .bind(command_id).bind(parent).execute(&mut **tx).await?;
        Ok(())
    }

    /// Grants this lease the links of its commands: of the signals and updates
    /// that its task has applied, and of a cancellation that still waits for
    /// its delivery.
    pub(super) async fn grant_command_traces(
        tx: &mut super::transaction::Transaction<'_, DB>, task_id: &str, attempt: i64, run_id: &str, cancellation: Option<&Value>,
    ) -> super::Result<()> {
        let Some(digest) = tx.trace_grant.clone() else { return Ok(()); };
        let mut commands = Vec::new();
        if let Some(command) = cancellation.and_then(pending_cancellation_command) {
            commands.push(command.to_owned());
        }
        for event in Self::query("SELECT workflow_command_id FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_task_id=$2
            AND event_type IN ('SignalApplied','UpdateApplied') ORDER BY sequence LIMIT 32")
            .bind(run_id).bind(task_id).fetch_all(&mut **tx).await?
        {
            commands.extend(DB::optional_string(&event, "workflow_command_id")?);
        }
        for command in commands {
            Self::query("UPDATE dw_command_trace_parents SET grant_task_id=$1,grant_attempt=$2,grant_incarnation_digest=$3 WHERE command_id=$4")
                .bind(task_id).bind(attempt).bind(&digest).bind(command).execute(&mut **tx).await?;
        }
        Ok(())
    }

    /// The granted commands with their trace parents, a cancellation first.
    pub(super) async fn command_traces_for_lease(&self, lease: &WorkflowLease<'_>, registration: &str) -> super::Result<Vec<(String, String)>> {
        let rows = Self::query("SELECT p.command_id,p.trace_parent,t.lease_expires_at FROM workflow_commands c
            JOIN dw_command_trace_parents p ON p.command_id=c.id
            JOIN workflow_tasks t ON t.id=p.grant_task_id AND t.attempt_count=p.grant_attempt AND t.workflow_run_id=c.workflow_run_id
            JOIN workflow_runs r ON r.id=t.workflow_run_id AND r.namespace=t.namespace
            WHERE c.workflow_run_id=$1 AND p.grant_incarnation_digest=$2 AND t.namespace=$3 AND t.id=$4
              AND t.lease_owner=$5 AND t.attempt_count=$6 AND t.status='leased' AND t.task_type='workflow'
              AND EXISTS (SELECT 1 FROM dw_worker_registration_incarnations w
                WHERE w.namespace=t.namespace AND w.worker_id=t.lease_owner AND w.token=$7 AND w.status='active')
            ORDER BY CASE WHEN c.command_type='request_cancellation' THEN 0 ELSE 1 END,c.command_sequence LIMIT 32")
            .bind(lease.run_id).bind(incarnation_digest(registration)).bind(self.namespace.as_ref())
            .bind(lease.task_id).bind(lease.owner).bind(lease.attempt).bind(registration)
            .fetch_all(&self.pool).await?;
        let mut commands = Vec::new();
        for row in rows {
            let command = DB::string(&row, "command_id")?;
            if let Some(parent) = Self::live_trace_parent(Some(row), lease)? {
                commands.push((command, parent));
            }
        }
        Ok(commands)
    }

    pub(super) async fn trace_parent_for_lease(&self, lease: &WorkflowLease<'_>, registration: &str) -> super::Result<Option<String>> {
        let row = Self::query("SELECT o.trace_parent,t.lease_expires_at FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id AND r.namespace=t.namespace JOIN dw_run_trace_origins o ON o.workflow_run_id=r.id WHERE t.namespace=$1 AND t.id=$2 AND r.id=$3 AND t.lease_owner=$4 AND t.attempt_count=$5 AND t.status='leased' AND t.task_type='workflow' AND EXISTS (SELECT 1 FROM dw_worker_registration_incarnations w WHERE w.namespace=t.namespace AND w.worker_id=t.lease_owner AND w.token=$6 AND w.status='active')")
            .bind(self.namespace.as_ref()).bind(lease.task_id).bind(lease.run_id).bind(lease.owner)
            .bind(lease.attempt).bind(registration).fetch_optional(&self.pool).await?;
        Self::live_trace_parent(row, lease)
    }

    fn live_trace_parent(row: Option<DB::Row>, lease: &WorkflowLease<'_>) -> super::Result<Option<String>> {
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
