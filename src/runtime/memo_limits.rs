//! The limits of a run: its memo, its pending steps, signals and updates, its
//! payloads, and what one transaction may add to its history.
const DEFAULT_BYTES: usize = 262_144;

/// The bytes a run's memo may take, or `None` without a limit.
pub(super) fn configured_limit() -> Option<usize> {
    limit("DW_V2_LIMIT_MEMO_SIZE_BYTES", Some(DEFAULT_BYTES))
}

/// A limit; zero turns its check off.
fn limit(name: &str, default: Option<usize>) -> Option<usize> {
    crate::settings::integer(name).map_or(default, |limit| usize::try_from(limit).ok().filter(|limit| *limit > 0))
}

/// `StructuralLimits::commandBatchSizeLimit`.
/// For an external worker, published PHP
/// uses it only to bound a parallel group's declared size and a cancellation
/// span.
pub(super) const COMMAND_BATCH_SIZE: i64 = 1000;

/// Published PHP's `history_transaction_bytes` default (Workflow #930).
pub(super) const PHP_HISTORY_TRANSACTION_BYTES: usize = 16_777_216;

/// Native's history-transaction byte ceiling when none is configured: PHP's
/// 16 MiB, or four times the workflow-task completion cap
/// (`limits.max_workflow_task_completion_bytes`, 32 MiB by default), whichever
/// is larger, so 128 MiB by default (.github#228).
///
/// PHP's 16 MiB, eight times its one-payload completion request, was set when
/// a completion could carry at most one payload limit. Native admits
/// completions of up to 16 payload limits (Server #1136), and a scheduled
/// activity's history event repeats its arguments, so with PHP's default any
/// fan-out completion between about 16 MiB and the advertised 32 MiB was
/// refused with `history_transaction_limit_exceeded` and its run could not
/// progress. A scheduled activity, child or timer records each argument it
/// carries in at most one event of the completion; a local activity's single
/// attempt records its arguments in its scheduled, started and completed
/// events. The fourth completion's worth covers the metadata each event adds
/// (about 1 KB, at most `history_transaction_size` events). Local activity
/// retries and heartbeats can still meet the ceiling, and are then refused
/// with the limit named. An explicitly configured value, including `0`, is
/// honored as is.
pub(super) fn default_history_bytes() -> usize {
    PHP_HISTORY_TRANSACTION_BYTES.max(super::payload_limits::max_completion_bytes().saturating_mul(4))
}

/// `StructuralLimits`' per-run signal and update ceilings and its
/// single-payload byte ceiling. `None` is a disabled check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StructuralLimits {
    /// Pending or running activities a run may hold
    /// (DW_V2_LIMIT_PENDING_ACTIVITIES; Workflow #933).
    pub pending_activities: Option<usize>,
    /// Open child workflows a run may hold (DW_V2_LIMIT_PENDING_CHILDREN).
    pub pending_children: Option<usize>,
    /// Pending timers a run may hold (DW_V2_LIMIT_PENDING_TIMERS).
    pub pending_timers: Option<usize>,
    /// Received signals a run may hold (DW_V2_LIMIT_PENDING_SIGNALS).
    pub pending_signals: Option<usize>,
    /// Accepted updates a run may hold (DW_V2_LIMIT_PENDING_UPDATES).
    pub pending_updates: Option<usize>,
    /// Bytes of one serialized payload blob (DW_V2_LIMIT_PAYLOAD_SIZE_BYTES).
    pub payload_bytes: Option<usize>,
    /// History events one transaction may write
    /// (DW_V2_LIMIT_HISTORY_TRANSACTION_SIZE; Workflow #930): a workflow task
    /// completion or a Waterline v1 projection import.
    pub history_events: Option<usize>,
    /// History bytes one transaction may write, measured as PHP measures an
    /// event (DW_V2_LIMIT_HISTORY_TRANSACTION_BYTES). Unset, it is
    /// [`default_history_bytes`].
    pub history_bytes: Option<usize>,
    /// Metered rows one workflow task completion may write: each history
    /// event and the run position it advances, and each local activity row
    /// (DW_V2_LIMIT_HISTORY_TRANSACTION_ROWS).
    pub history_rows: Option<usize>,
}

impl Default for StructuralLimits {
    fn default() -> Self {
        Self {
            pending_activities: Some(2000),
            pending_children: Some(1000),
            pending_timers: Some(2000),
            pending_signals: Some(5000),
            pending_updates: Some(500),
            payload_bytes: Some(2_097_152),
            history_events: Some(5000),
            history_bytes: Some(default_history_bytes()),
            history_rows: Some(20_000),
        }
    }
}

impl StructuralLimits {
    pub fn from_env() -> Self {
        let default = Self::default();
        Self {
            pending_activities: limit("DW_V2_LIMIT_PENDING_ACTIVITIES", default.pending_activities),
            pending_children: limit("DW_V2_LIMIT_PENDING_CHILDREN", default.pending_children),
            pending_timers: limit("DW_V2_LIMIT_PENDING_TIMERS", default.pending_timers),
            pending_signals: limit("DW_V2_LIMIT_PENDING_SIGNALS", default.pending_signals),
            pending_updates: limit("DW_V2_LIMIT_PENDING_UPDATES", default.pending_updates),
            payload_bytes: limit("DW_V2_LIMIT_PAYLOAD_SIZE_BYTES", default.payload_bytes),
            history_events: limit("DW_V2_LIMIT_HISTORY_TRANSACTION_SIZE", default.history_events),
            history_bytes: limit("DW_V2_LIMIT_HISTORY_TRANSACTION_BYTES", default.history_bytes),
            history_rows: limit("DW_V2_LIMIT_HISTORY_TRANSACTION_ROWS", default.history_rows),
        }
    }
}

/// The pending rows a completion command adds one of.
#[derive(Clone, Copy, Debug)]
pub(super) enum Pending {
    Activities,
    Children,
    Timers,
}

/// One exceeded ceiling, as `StructuralLimitExceededException` reports it.
#[derive(Clone, Debug)]
pub(super) struct Exceeded {
    pub(super) kind: &'static str,
    pub(super) value: i64,
    pub(super) configured: i64,
    pub(super) message: String,
}

impl Exceeded {
    fn new(kind: &'static str, value: usize, configured: usize, message: String) -> Self {
        let int = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
        Self { kind, value: int(value), configured: int(configured), message }
    }

    /// `guardPendingActivities`, `guardPendingChildren` and
    /// `guardPendingTimers` (Workflow #933): a run's pending rows of that kind
    /// at or above the ceiling.
    pub(super) fn pending(kind: Pending, limit: Option<usize>, count: i64) -> Option<Self> {
        let (limit, count) = (limit?, usize::try_from(count).unwrap_or(0));
        let (name, noun) = match kind {
            Pending::Activities => ("pending_activity_count", "pending activities"),
            Pending::Children => ("pending_child_count", "pending child workflows"),
            Pending::Timers => ("pending_timer_count", "pending timers"),
        };
        (count >= limit).then(|| Self::new(name, count, limit,
            format!("Structural limit exceeded: {count} {noun} (limit {limit}).")))
    }

    /// The worker's refusal of a completion that met this ceiling, as
    /// `WorkerController` answers `StructuralLimitExceededException`: 422,
    /// nothing recorded.
    pub(super) fn worker_refusal(&self, task_id: &str, attempt: &serde_json::Value) -> super::RuntimeError {
        super::RuntimeError::Protocol {
            status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            response: serde_json::json!({"task_id":task_id,"workflow_task_attempt":attempt,"outcome":"rejected",
                "recorded":false,"error":self.message,"reason":"structural_limit_exceeded","limit_kind":self.kind,
                "current_value":self.value,"configured_limit":self.configured}),
        }
    }

    /// `guardPendingSignals`: received signals at or above the ceiling.
    pub(super) fn pending_signals(limit: Option<usize>, count: i64) -> Option<Self> {
        let (limit, count) = (limit?, usize::try_from(count).unwrap_or(0));
        (count >= limit).then(|| Self::new("pending_signal_count", count, limit,
            format!("Structural limit exceeded: {count} pending signals (limit {limit}).")))
    }

    /// `guardPendingUpdates`: accepted updates at or above the ceiling.
    pub(super) fn pending_updates(limit: Option<usize>, count: i64) -> Option<Self> {
        let (limit, count) = (limit?, usize::try_from(count).unwrap_or(0));
        (count >= limit).then(|| Self::new("pending_update_count", count, limit,
            format!("Structural limit exceeded: {count} pending updates (limit {limit}).")))
    }

    /// `guardPayloadSize`: a serialized blob longer than the ceiling.
    pub(super) fn payload(limit: Option<usize>, blob: &str) -> Option<Self> {
        let (limit, bytes) = (limit?, blob.len());
        (bytes > limit).then(|| Self::new("payload_size", bytes, limit,
            format!("Structural limit exceeded: payload size {bytes} bytes (limit {limit} bytes).")))
    }

    /// The command payload's diagnostic fields
    /// (`structuralLimitExceededCommandPayloadAttributes`).
    /// The limit's fields on a control-plane refusal, as the memo route
    /// answers them.
    pub(super) fn answer_fields(&self) -> serde_json::Value {
        serde_json::json!({"limit_kind":self.kind,"current_value":self.value,
            "configured_limit":self.configured,"message":self.message})
    }

    pub(super) fn fields(&self) -> serde_json::Value {
        serde_json::json!({"structural_limit_kind":self.kind,"structural_limit_value":self.value,
            "structural_limit_configured":self.configured})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_history_byte_default_covers_four_completion_caps() {
        // .github#228: the default 2 MiB payload limit gives a 32 MiB
        // completion cap, so 128 MiB; never below PHP's 16 MiB.
        assert_eq!(super::super::payload_limits::max_completion_bytes(), 33_554_432);
        assert_eq!(default_history_bytes(), 134_217_728);
        assert_eq!(StructuralLimits::default().history_bytes, Some(134_217_728));
        assert!(default_history_bytes() >= PHP_HISTORY_TRANSACTION_BYTES);
    }

    #[test]
    fn structural_ceilings_name_what_exceeded_them() {
        let signals = Exceeded::pending_signals(Some(2), 2).unwrap();
        assert_eq!((signals.kind, signals.value, signals.configured), ("pending_signal_count", 2, 2));
        assert_eq!(signals.message, "Structural limit exceeded: 2 pending signals (limit 2).");
        assert!(Exceeded::pending_signals(Some(2), 1).is_none());
        assert!(Exceeded::pending_updates(None, 900).is_none());
        let payload = Exceeded::payload(Some(300), &"x".repeat(556)).unwrap();
        assert_eq!(payload.message, "Structural limit exceeded: payload size 556 bytes (limit 300 bytes).");
        assert!(Exceeded::payload(Some(300), &"x".repeat(300)).is_none());
    }
}
