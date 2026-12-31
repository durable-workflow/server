//! `HistoryRetentionEnforcer`: a closed run past its namespace's retention
//! loses its details, as published PHP prunes it. The run row stays, marked
//! with `details_pruned_at`.
//!
//! A pruned run's external payloads go with it, as PHP's
//! `ExternalPayloadRetentionCleanup::deleteForRun` deletes them: each native
//! reference no retained run still holds loses its registration, and its
//! object too when no other namespace registers it (`retention_payloads`).
//! A run holding a reference native cannot settle (PHP's stored format, an
//! envelope, or one on a stream), or an open abandoned activity, is skipped
//! with its reason, so a prune never strands or loses data PHP would have
//! handled. Inbound message streams are released as PHP's
//! `MessageStreamRetentionCleanup` releases them.
use super::validation::{self, Rule, Rules};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Mutex, OnceLock},
    time::Instant,
};

/// The most runs one status read or pass considers.
pub(super) const MAX_LIMIT: i64 = 100;
const KEPT_LOG_SECONDS: u64 = 3600;
/// PHP's inline pass prunes one run per namespace at most once a minute.
const INLINE_THROTTLE_SECONDS: u64 = 60;
/// How often the native maintenance loop runs retention (Server #633).
pub(super) const MAINTENANCE_INTERVAL_SECONDS: u64 = 60;
/// The most batches of `MAX_LIMIT` runs one namespace prunes per
/// maintenance turn: up to 1,000 runs a minute.
pub(super) const MAINTENANCE_BATCHES: usize = 10;

/// Where the maintenance scan of `namespace` resumes: past the runs earlier
/// turns could not prune, so held runs at the head of the oldest-first order
/// cannot stall retention behind them (Server #500). Pruned runs leave the
/// scan, so only the unpruned ones count. The scan restarts from the oldest
/// run whenever it reaches the end.
pub(super) fn maintenance_offset(namespace: &str, update: Option<i64>) -> i64 {
    static OFFSETS: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    let mut offsets = OFFSETS.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(offset) = update {
        offsets.insert(namespace.to_owned(), offset);
    }
    offsets.get(namespace).copied().unwrap_or(0)
}

/// What a prune deletes of a run, in order: report key, statement, and how many times it binds the run id.
pub(super) const PRUNED: &[(&str, &str, usize)] = &[
    ("activity_attempts_deleted", "DELETE FROM activity_attempts WHERE workflow_run_id=$1", 1),
    ("updates_deleted", "DELETE FROM workflow_updates WHERE workflow_run_id=$1 OR requested_workflow_run_id=$2 OR resolved_workflow_run_id=$3", 3),
    ("signals_deleted", "DELETE FROM workflow_signal_records WHERE workflow_run_id=$1 OR requested_workflow_run_id=$2 OR resolved_workflow_run_id=$3", 3),
    ("child_calls_deleted", "DELETE FROM workflow_child_calls WHERE parent_workflow_run_id=$1", 1),
    ("links_deleted", "DELETE FROM workflow_links WHERE parent_workflow_run_id=$1 OR child_workflow_run_id=$2", 2),
    ("activity_executions_deleted", "DELETE FROM activity_executions WHERE workflow_run_id=$1", 1),
    ("commands_deleted", "DELETE FROM workflow_commands WHERE workflow_run_id=$1 OR requested_workflow_run_id=$2 OR resolved_workflow_run_id=$3", 3),
    ("failures_deleted", "DELETE FROM workflow_failures WHERE workflow_run_id=$1", 1),
    ("run_waits_deleted", "DELETE FROM workflow_run_waits WHERE workflow_run_id=$1", 1),
    ("timers_deleted", "DELETE FROM workflow_run_timers WHERE workflow_run_id=$1", 1),
    ("memos_deleted", "DELETE FROM workflow_memos WHERE workflow_run_id=$1", 1),
    ("search_attributes_deleted", "DELETE FROM workflow_search_attributes WHERE workflow_run_id=$1", 1),
    ("history_events_deleted", "DELETE FROM workflow_history_events WHERE workflow_run_id=$1", 1),
    ("tasks_deleted", "DELETE FROM workflow_tasks WHERE workflow_run_id=$1", 1),
    ("run_summary_deleted", "DELETE FROM workflow_run_summaries WHERE id=$1", 1),
];

/// Native's request-key intent digests for the commands `commands_deleted`
/// removes (Server #934). Not part of PHP's report, so it is not in
/// [`PRUNED`]; it runs before that list, while the commands still name them,
/// so an argument digest never outlives its command.
pub(super) const COMMAND_INTENTS_PRUNED: &str = "DELETE FROM dw_command_intents WHERE command_id IN (SELECT id FROM workflow_commands WHERE workflow_run_id=$1 OR requested_workflow_run_id=$2 OR resolved_workflow_run_id=$3)";
pub(super) const COMMAND_INTENTS_PRUNED_BINDS: usize = 3;

/// Core's `WorkflowRunRetentionCleanup` deletes a run's child supervisions
/// with it (Server #1184): each row belongs to the run that applies the
/// policy and outlives the earlier run that started the child.
pub(super) const CHILD_SUPERVISIONS_PRUNED: &str = "DELETE FROM dw_child_supervisions WHERE supervising_workflow_run_id=$1";

/// PHP's terminal run statuses.
pub(super) fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "terminated")
}

/// A text column holding a stored external payload reference, PHP's or
/// native's, or an external storage envelope.
macro_rules! reference {
    ($column:literal) => {
        concat!(
            "(", $column, " LIKE '%dw-external-payload:v1:%' OR ", $column, " LIKE '%dw-native-external-payload-v1:%' OR ",
            $column, " LIKE '%external_storage%' OR ", $column, " LIKE '%external_payload%')"
        )
    };
}

pub(super) use reference;

/// The run's payload columns that can hold an external reference, each
/// value that may hold one. External side-effect and child result references
/// are read separately from history. Native writes its other references as a whole
/// column value (`retention_payloads::native_reference`); any other value
/// holding a reference marker keeps the run.
pub(super) const REFERENCE_VALUES: &str = concat!(
    "SELECT arguments AS value FROM workflow_runs WHERE id=$1 AND ", reference!("arguments"),
    " UNION ALL SELECT output FROM workflow_runs WHERE id=$2 AND ", reference!("output"),
    " UNION ALL SELECT payload FROM workflow_commands WHERE workflow_run_id=$3 AND ", reference!("payload"),
    " UNION ALL SELECT arguments FROM workflow_signal_records WHERE workflow_run_id=$4 AND ", reference!("arguments"),
    " UNION ALL SELECT arguments FROM workflow_updates WHERE workflow_run_id=$5 AND ", reference!("arguments"),
    " UNION ALL SELECT result FROM workflow_updates WHERE workflow_run_id=$6 AND ", reference!("result"),
    " UNION ALL SELECT arguments FROM activity_executions WHERE workflow_run_id=$7 AND ", reference!("arguments"),
    " UNION ALL SELECT result FROM activity_executions WHERE workflow_run_id=$8 AND ", reference!("result"),
);
pub(super) const REFERENCE_VALUE_BINDS: usize = 8;

/// Whether a run other than `$1` that keeps its details still holds a
/// reference whose id matches the `LIKE` pattern, in the columns of
/// `REFERENCE_VALUES`: `isReferencedByRetainedRun` for native references.
/// Binds alternate the pruned run and the pattern, one per position.
pub(super) const RETAINED_SQL: &str = concat!(
    "SELECT (SELECT COUNT(*) FROM workflow_runs WHERE id<>$1 AND details_pruned_at IS NULL AND (arguments LIKE $2 OR output LIKE $3))",
    "+(SELECT COUNT(*) FROM workflow_commands WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE id<>$4 AND details_pruned_at IS NULL) AND payload LIKE $5)",
    "+(SELECT COUNT(*) FROM workflow_signal_records WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE id<>$6 AND details_pruned_at IS NULL) AND arguments LIKE $7)",
    "+(SELECT COUNT(*) FROM workflow_updates WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE id<>$8 AND details_pruned_at IS NULL) AND (arguments LIKE $9 OR result LIKE $10))",
    "+(SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE id<>$11 AND details_pruned_at IS NULL) AND (arguments LIKE $12 OR result LIKE $13))",
);
/// `RETAINED_SQL`'s binds: true for the run id, false for the pattern.
pub(super) const RETAINED_BINDS: [bool; 13] =
    [true, false, false, true, false, true, false, true, false, false, true, false, false];

/// Inbound message stream items on the run's instance holding a reference:
/// retention blanks or deletes them, and native does not settle the stored
/// object behind one. Nothing writes such an item today (append and takeover
/// refuse external references), so this only keeps a later change from
/// stranding objects.
const INBOUND_REFERENCES_SQL: &str = concat!(
    "SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE stream_id IN (SELECT id FROM workflow_inbound_streams WHERE workflow_instance_id IN (SELECT workflow_instance_id FROM workflow_runs WHERE id=$1)) AND ", reference!("payload_blob"),
);

/// PHP's error outcome when deleting a run's external payload fails: an
/// unavailable driver, an active online-backup hold, or a storage or
/// registry failure. The prune rolls back and keeps the run, its object and
/// its registration for a later pass.
pub(super) const PAYLOAD_CLEANUP_FAILED: &str = "Unable to delete external payload reference during retention cleanup.";

/// The run's durable workflow streams, deleted with it as PHP's
/// `HistoryRetentionEnforcer::pruneRun` deletes them (Server #774): report
/// key, if any, and statement binding the run id once.
pub(super) const DURABLE_STREAMS: &[(Option<&str>, &str)] = &[
    (Some("durable_stream_items_deleted"), "DELETE FROM workflow_durable_stream_items WHERE workflow_run_id=$1"),
    (None, "DELETE FROM dw_stream_reclaims WHERE workflow_run_id=$1"),
    (Some("durable_streams_deleted"), "DELETE FROM workflow_durable_streams WHERE workflow_run_id=$1"),
];

/// `MessageStreamRetentionCleanup::apply`'s counts in the prune report.
pub(super) const STREAM_COUNTS: [&str; 3] =
    ["message_streams_deleted", "message_stream_items_deleted", "message_stream_items_compacted"];

/// Counts that hold a run's details, the run-id binds of each, and the
/// skip reason. An abandoned activity's hold is read from history. Durable
/// workflow streams go with the run (`DURABLE_STREAMS`).
pub(super) const HOLDS: &[(&str, usize, &str)] = &[(INBOUND_REFERENCES_SQL, 1, "external_payload_cleanup_unavailable")];

/// `MessageStreamRetentionCleanup::planForRun`'s plan for one run: the
/// instance's inbound streams, whether they all go with the instance's last
/// retained run, and otherwise each stream whose cursor checkpoint belongs
/// to a retained later run, with that cursor.
#[derive(Default)]
pub(super) struct StreamPlan {
    pub(super) stream_ids: Vec<i64>,
    pub(super) delete_instance_state: bool,
    pub(super) checkpointed: Vec<(i64, i64)>,
}

/// `HistoryRetentionEnforcer::retentionPolicy`.
pub(super) struct Policy {
    pub(super) forever: bool,
    pub(super) days: Option<i64>,
    pub(super) cutoff: Option<DateTime<Utc>>,
}

impl Policy {
    pub(super) fn new(mode: Option<&str>, days: Option<i64>, now: DateTime<Utc>, default_days: i64) -> Self {
        let forever = mode == Some("forever");
        let days = (!forever).then(|| days.unwrap_or(default_days));
        Self { forever, days, cutoff: days.map(|days| now - Duration::days(days)) }
    }

    /// The policy fields of PHP's status and pass responses.
    pub(super) fn fields(&self, namespace: &str) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("namespace".into(), json!(namespace));
        fields.insert("retention_mode".into(), json!(if self.forever { "forever" } else { "bounded" }));
        fields.insert("retention_days".into(), json!(self.days));
        fields.insert(
            "cutoff".into(),
            json!(self.cutoff.map(|cutoff| cutoff.format("%Y-%m-%dT%H:%M:%S+00:00").to_string())),
        );
        fields
    }
}

pub(super) fn limit(value: Option<i64>) -> i64 {
    value.unwrap_or(MAX_LIMIT).min(MAX_LIMIT)
}

/// The `limit` of the status endpoints.
pub(super) fn status_limit(value: Option<&str>) -> super::Result<i64> {
    const RULES: &Rules = &[("limit", &[Rule::Nullable, Rule::Integer, Rule::Min(1)])];
    let query = validation::query_fields(value.map(|text| ("limit", text)), RULES);
    validation::validate(&query, RULES)?;
    Ok(limit(query["limit"].as_i64()))
}

pub(super) const RUN_IDS: &Rules = &[
    ("limit", &[Rule::Nullable, Rule::Integer, Rule::Min(1)]),
    ("run_ids", &[Rule::Nullable, Rule::List, Rule::Max(MAX_LIMIT)]),
    ("run_ids.*", &[Rule::String, Rule::Min(1), Rule::Max(128)]),
];

pub(super) const EXECUTION_IDS: &Rules = &[
    ("limit", &[Rule::Nullable, Rule::Integer, Rule::Min(1)]),
    ("execution_ids", &[Rule::Nullable, Rule::List, Rule::Max(MAX_LIMIT)]),
    ("execution_ids.*", &[Rule::String, Rule::Min(1), Rule::Max(128)]),
];

/// The request of a retention or activity timeout pass: the limit, and the
/// ids in `field` that `rules` allow.
pub(super) fn pass_request(body: &Value, field: &str, rules: &Rules) -> super::Result<(i64, Vec<String>)> {
    let body = validation::request_fields(body.clone());
    validation::validate(&body, rules)?;
    let ids = body[field].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    Ok((limit(body["limit"].as_i64()), ids))
}

/// What a prune attempt did to one run.
pub(super) enum Outcome {
    /// The deletes and the external payloads deleted.
    Pruned(Map<String, Value>, i64),
    Skipped(&'static str),
    Error(String),
}

/// Logs what a pass had to keep, as its namespace, ID and reason: one line for
/// each namespace and reason, with the number and an example. The passes run
/// every minute and may keep the same for days, so a line appears at most once
/// an hour in this process.
pub(super) fn log_kept<'a>(event: &'static str, kept: impl Iterator<Item = (&'a str, &'a str, &'a str)>) {
    static LOGGED: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut logged = LOGGED.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for line in kept_lines(event, kept, &mut logged, Instant::now()) {
        eprintln!("{line}");
    }
}

fn kept_lines<'a>(
    event: &'static str,
    kept: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
    logged: &mut HashMap<String, Instant>,
    at: Instant,
) -> Vec<Value> {
    let mut groups: BTreeMap<_, Vec<&str>> = BTreeMap::new();
    for (namespace, id, reason) in kept {
        groups.entry((namespace, reason)).or_default().push(id);
    }
    logged.retain(|_, last| at.duration_since(*last).as_secs() < KEPT_LOG_SECONDS);
    groups.into_iter()
        .filter(|((namespace, reason), _)| {
            let key = format!("{event}/{namespace}/{reason}");
            !logged.contains_key(&key) && logged.insert(key, at).is_none()
        })
        .map(|((namespace, reason), ids)| {
            json!({"event": event, "namespace": namespace, "reason": reason, "count": ids.len(), "example": ids[0]})
        })
        .collect()
}

/// `runPass`'s report over each run's outcome.
pub(super) fn report(outcomes: Vec<(String, Outcome)>) -> Map<String, Value> {
    let (mut pruned, mut skipped, mut failed) = (0, 0, 0);
    let processed = outcomes.len();
    let results: Vec<Value> = outcomes
        .into_iter()
        .map(|(run_id, outcome)| match outcome {
            Outcome::Pruned(deleted, external_payloads) => {
                pruned += 1;
                json!({"run_id": run_id, "outcome": "pruned", "history_events_deleted": deleted["history_events_deleted"],
                    "tasks_deleted": deleted["tasks_deleted"], "external_payloads_deleted": external_payloads, "deleted": deleted})
            }
            Outcome::Skipped(reason) => {
                skipped += 1;
                json!({"run_id": run_id, "outcome": "skipped", "reason": reason})
            }
            Outcome::Error(reason) => {
                failed += 1;
                json!({"run_id": run_id, "outcome": "error", "reason": reason})
            }
        })
        .collect();
    let mut report = Map::new();
    report.insert("processed".into(), json!(processed));
    report.insert("pruned".into(), json!(pruned));
    report.insert("skipped".into(), json!(skipped));
    report.insert("failed".into(), json!(failed));
    report.insert("results".into(), json!(results));
    report
}

/// `runInlinePass`'s throttle: at most one inline pass per namespace a
/// minute in this process.
pub(super) fn inline_pass_due(namespace: &str) -> bool {
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    match last.get(namespace) {
        Some(at) if now.duration_since(*at).as_secs() < INLINE_THROTTLE_SECONDS => false,
        _ => {
            last.insert(namespace.to_owned(), now);
            true
        }
    }
}

/// `WorkflowStreamRetention::runInlinePass`'s throttle: at most one stream
/// pass a minute per namespace in this process.
pub(super) fn inline_stream_pass_due(namespace: &str) -> bool {
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    match last.get(namespace) {
        Some(at) if now.duration_since(*at).as_secs() < INLINE_THROTTLE_SECONDS => false,
        _ => {
            last.insert(namespace.to_owned(), now);
            true
        }
    }
}

/// `runInlinePass`'s heartbeat report.
pub(super) fn inline_report(throttled: bool, report: Option<&Map<String, Value>>) -> Value {
    let count = |key: &str| report.and_then(|report| report.get(key)).cloned().unwrap_or(json!(0));
    json!({"throttled": throttled, "processed": count("processed"), "pruned": count("pruned"),
        "skipped": count("skipped"), "failed": count("failed")})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_stays_is_logged_once_an_hour_for_each_reason() {
        let mut logged = HashMap::new();
        let start = Instant::now();
        let held = [("default", "a", "backup"), ("default", "b", "backup"), ("other", "c", "backup")];
        let mut lines = |minute: u64, kept: &[(&'static str, &'static str, &'static str)]| {
            kept_lines("kept", kept.iter().copied(), &mut logged, start + std::time::Duration::from_secs(60 * minute))
        };
        let first = json!({"event": "kept", "namespace": "default", "reason": "backup", "count": 2, "example": "a"});
        assert_eq!(lines(0, &held), [first.clone(), json!({"event": "kept", "namespace": "other", "reason": "backup", "count": 1, "example": "c"})]);
        for minute in 1..60 {
            assert!(lines(minute, &held).is_empty(), "{minute}");
        }
        assert_eq!(lines(30, &[("default", "a", "storage")]).len(), 1, "a new reason");
        assert_eq!(lines(60, &held)[0], first);
    }

    #[test]
    fn every_delete_binds_the_run_once_per_reference() {
        for (_, sql, binds) in PRUNED {
            assert_eq!(sql.matches('$').count(), *binds, "{sql}");
        }
        assert_eq!(PRUNED.last().unwrap().0, "run_summary_deleted");
        // One placeholder per position, in order, as MySQL binds them.
        let placeholders = |sql: &str, binds: usize| {
            let found: Vec<usize> = sql.split('$').skip(1)
                .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap())
                .collect();
            assert_eq!(found, (1..=binds).collect::<Vec<_>>(), "{sql}");
        };
        for (sql, binds, _) in HOLDS {
            placeholders(sql, *binds);
        }
        placeholders(REFERENCE_VALUES, REFERENCE_VALUE_BINDS);
        placeholders(COMMAND_INTENTS_PRUNED, COMMAND_INTENTS_PRUNED_BINDS);
        placeholders(RETAINED_SQL, RETAINED_BINDS.len());
    }

    #[test]
    fn policies_follow_php() {
        let now = DateTime::parse_from_rfc3339("2026-10-21T12:00:00Z").unwrap().with_timezone(&Utc);
        let bounded = Policy::new(Some("bounded"), Some(7), now, 30);
        assert_eq!(bounded.fields("default")["cutoff"], "2026-10-14T12:00:00+00:00");
        let forever = Policy::new(Some("forever"), Some(7), now, 30);
        assert_eq!((forever.days, forever.cutoff), (None, None));
        assert_eq!(forever.fields("default")["retention_mode"], "forever");
        assert_eq!(limit(Some(500)), 100);
        assert_eq!(limit(None), 100);
    }

    #[test]
    fn reports_count_each_outcome() {
        let mut deleted = Map::new();
        deleted.insert("history_events_deleted".into(), json!(3));
        deleted.insert("tasks_deleted".into(), json!(1));
        let report = report(vec![
            ("a".into(), Outcome::Pruned(deleted, 2)),
            ("b".into(), Outcome::Skipped("run_not_terminal")),
            ("c".into(), Outcome::Error("boom".into())),
        ]);
        assert_eq!((report["processed"].clone(), report["pruned"].clone(), report["skipped"].clone(), report["failed"].clone()),
            (json!(3), json!(1), json!(1), json!(1)));
        assert_eq!(report["results"][0]["history_events_deleted"], 3);
        assert_eq!(report["results"][0]["external_payloads_deleted"], 2);
        assert!(report["results"][1].get("external_payloads_deleted").is_none());
        assert_eq!(inline_report(true, None), json!({"throttled":true,"processed":0,"pruned":0,"skipped":0,"failed":0}));
    }
}
