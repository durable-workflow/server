//! Published all barriers retain every qualified authored ancestor.
//!
//! A group frame may record an explicit failure policy
//! (`parallel_group_policy`, .github#232 contract version 1). The policy
//! belongs to the group's identity: every member's frame for that group
//! agrees on it, including on its absence, and the flattened fields repeat
//! the innermost frame's. Absence keeps the recording binding's legacy
//! behavior and is never rewritten as an explicit policy.
use super::transaction::Transaction;
use super::{Result, backend::Backend, refuse, store::Store};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeMap, BTreeSet};

pub(super) use super::step_outcomes::GROUP_POLICY as POLICY;

/// The explicit policies native records and runs. A known policy outside
/// this list is refused at admission, before any write, until its runtime
/// behavior is implemented here; it is never recorded as a legacy group.
/// `propagate` keeps the fail-fast wake. `settle` wakes the workflow once
/// every member has an outcome, whatever it is. `cancel_remaining`
/// cancels open siblings before waking for the first failure.
pub(super) const ADMITTED_POLICIES: &[&str] = &["propagate", "cancel_remaining", "settle"];

/// Whether a member's path contains a `settle` group: its failure does not
/// wake the workflow until every member of that group has an outcome.
pub(super) fn settles(metadata: &Value) -> bool {
    metadata["parallel_group_path"].as_array()
        .is_some_and(|path| path.iter().any(|group| group[POLICY] == "settle"))
}

pub(super) fn records_member_wake(metadata: &Value, kind: &str) -> bool {
    !super::selections::is_selection(metadata) && !settles(metadata)
        && metadata["parallel_group_path"].as_array().is_some_and(|groups| {
            !groups.is_empty() && groups.iter().all(|group| group["parallel_group_kind"] == kind)
        })
}

pub(super) fn invalid() -> super::RuntimeError {
    refuse(
        StatusCode::UNPROCESSABLE_ENTITY,
        "development_parallel_group_unqualified",
    )
}

/// A frame's recorded policy: absent, or exactly one version 1 name. A null,
/// empty, non-string or unknown value is refused, never read as absence.
fn policy(value: &Value) -> Result<Option<&str>> {
    match value.get(POLICY) {
        None => Ok(None),
        Some(policy) => policy
            .as_str()
            .filter(|policy| super::worker_admission::GROUP_POLICIES.contains(policy))
            .map(Some)
            .ok_or_else(invalid),
    }
}

/// The explicit policies a command's group frames record, if any.
pub(super) fn explicit_policies(command: &Value) -> BTreeSet<String> {
    let mut policies = BTreeSet::new();
    let frames = command["parallel_group_path"].as_array().into_iter().flatten();
    for frame in frames.chain(std::iter::once(command)) {
        if let Some(policy) = frame.get(POLICY).and_then(Value::as_str) {
            policies.insert(policy.to_owned());
        }
    }
    policies
}

fn entry(value: &Value, leaf: &str) -> Result<Value> {
    let policy = policy(value)?;
    let base = value["parallel_group_base_sequence"]
        .as_i64()
        .filter(|base| *base > 0)
        .ok_or_else(invalid)?;
    let size = value["parallel_group_size"]
        .as_i64()
        .filter(|size| (1..=super::memo_limits::COMMAND_BATCH_SIZE).contains(size))
        .ok_or_else(invalid)?;
    let index = value["parallel_group_index"]
        .as_i64()
        .filter(|index| (0..size).contains(index))
        .ok_or_else(invalid)?;
    let kind = value["parallel_group_kind"]
        .as_str()
        .filter(|kind| *kind == leaf || *kind == "mixed")
        .ok_or_else(invalid)?;
    if value
        .get("parallel_group_mode")
        .is_some_and(|mode| !mode.is_null() && mode != "all")
        || base.checked_add(size).is_none()
    {
        return Err(invalid());
    }
    let prefix = match kind {
        "activity" => "parallel-activities",
        "timer" => "parallel-timers",
        "child" => "parallel-children",
        _ => "parallel-calls",
    };
    if value["parallel_group_id"] != format!("{prefix}:{base}:{size}") {
        return Err(invalid());
    }
    let mut entry = json!({"parallel_group_id":value["parallel_group_id"],"parallel_group_kind":kind,
        "parallel_group_base_sequence":base,"parallel_group_size":size,"parallel_group_index":index});
    if let Some(policy) = policy {
        entry[POLICY] = json!(policy);
    }
    Ok(entry)
}

pub(super) fn metadata(value: &Value, kind: &str) -> Result<Value> {
    validate_metadata(value, kind, false)
}

pub(super) fn selected_child_metadata(value: &Value) -> Result<Value> {
    validate_metadata(value, "child", true)
}

fn validate_metadata(value: &Value, kind: &str, selected_children: bool) -> Result<Value> {
    // A condition wait is a member as in Core's grouped condition wait
    // (Server #1142): kind `condition`, ids `parallel-calls:<base>:<size>`.
    if !matches!(kind, "activity" | "timer" | "child" | "condition") {
        return Err(invalid());
    }
    let top = entry(value, kind)?;
    let path = value["parallel_group_path"]
        .as_array()
        .filter(|path| !path.is_empty())
        .ok_or_else(invalid)?;
    // Only a child-only all barrier may be nested inside a selection. Outside
    // a selection a child is a member of a child-only barrier (including
    // nested child-only barriers, Server #2244), of a mixed group (Server
    // #1826), or of a child-only barrier nested in mixed groups; a child-only
    // group cannot enclose a mixed group, and every frame is distinct.
    if kind == "child" && !selected_children {
        let kinds: Vec<_> = path.iter().map(|entry| entry["parallel_group_kind"].as_str()).collect();
        let admitted = kinds.iter().all(|kind| matches!(*kind, Some("child" | "mixed")))
            && !kinds.windows(2).any(|pair| pair == [Some("child"), Some("mixed")]);
        let ids: BTreeSet<_> = path.iter().map(|entry| entry["parallel_group_id"].to_string()).collect();
        if !admitted || ids.len() != path.len() {
            return Err(invalid());
        }
    }
    if kind == "child" && selected_children
        && (top["parallel_group_kind"] != "child" || path.iter().any(|entry| entry["parallel_group_kind"] != "child"))
    {
        return Err(invalid());
    }
    let path = path
        .iter()
        .map(|value| entry(value, kind))
        .collect::<Result<Vec<_>>>()?;
    if path.last() != Some(&top) {
        return Err(invalid());
    }
    // Nested frames must agree on one policy, or all be legacy, until mixed
    // outcome composition is qualified. A child barrier selected as one
    // selection member keeps the legacy contract: the selection decides
    // its winner and handles.
    if path.iter().any(|group| group.get(POLICY) != top.get(POLICY))
        || (selected_children && top.get(POLICY).is_some())
    {
        return Err(invalid());
    }
    let sequence = top["parallel_group_base_sequence"].as_i64().unwrap()
        + top["parallel_group_index"].as_i64().unwrap();
    let mut parent = None;
    for group in &path {
        let base = group["parallel_group_base_sequence"].as_i64().unwrap();
        let size = group["parallel_group_size"].as_i64().unwrap();
        if base + group["parallel_group_index"].as_i64().unwrap() != sequence
            || parent.is_some_and(|(start, end)| base < start || base + size > end)
        {
            return Err(invalid());
        }
        parent = Some((base, base + size));
    }
    // The flattened policy follows the path, as the contract's histories
    // record it.
    let mut result = top;
    let policy = result.as_object_mut().unwrap().shift_remove(POLICY);
    result["parallel_group_path"] = json!(path);
    if let Some(policy) = policy {
        result[POLICY] = policy;
    }
    Ok(result)
}

/// A group must have all its leaves in one atomic batch.
pub(super) fn validate_batch(commands: &[Value]) -> Result<()> {
    let mut groups = BTreeMap::<String, (Value, BTreeMap<i64, usize>)>::new();
    for (offset, command) in commands.iter().enumerate() {
        if command.get("parallel_group_path").is_none()
            || command["parallel_group_mode"] == "select"
        {
            continue;
        }
        let kind = match command["type"].as_str() {
            Some("schedule_activity") => "activity",
            Some("start_timer") => "timer",
            Some("start_child_workflow") => "child",
            Some("open_condition_wait") => "condition",
            _ => return Err(invalid()),
        };
        let metadata = super::selections::metadata(command, kind)?;
        for entry in metadata["parallel_group_path"].as_array().unwrap().iter()
            .filter(|entry| entry["parallel_group_mode"] != "select")
        {
            let mut descriptor = entry.clone();
            let index = descriptor
                .as_object_mut()
                .unwrap()
                .remove("parallel_group_index")
                .unwrap()
                .as_i64()
                .unwrap();
            let (expected, members) = groups
                .entry(entry["parallel_group_id"].as_str().unwrap().into())
                .or_insert_with(|| (descriptor.clone(), BTreeMap::new()));
            if *expected != descriptor
                || members
                    .insert(index, offset)
                    .is_some_and(|prior| prior != offset)
            {
                return Err(invalid());
            }
        }
    }
    for (descriptor, members) in groups.values() {
        if members.len() != descriptor["parallel_group_size"].as_u64().unwrap() as usize {
            return Err(invalid());
        }
    }
    Ok(())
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
    /// The policies a worker registration's version 1 descriptor lists. A
    /// worker without the descriptor supports none.
    pub(super) fn registered_policies(worker: &DB::Row) -> Result<Vec<String>> {
        Ok(DB::optional_document_row(worker, "capability_manifest")?
            .and_then(|manifest| manifest[super::worker_admission::PARALLEL_GROUP_POLICIES]["policies"].as_array().cloned())
            .into_iter()
            .flatten()
            .filter_map(|policy| policy.as_str().filter(|policy| super::worker_admission::GROUP_POLICIES.contains(policy)).map(str::to_owned))
            .collect())
    }

    /// The replacement-worker fence: a worker replays or claims a run only
    /// if its registered descriptor lists every explicit policy the run's
    /// retained history records, including groups that already closed. A
    /// legacy worker therefore never takes an explicit-policy run, whatever
    /// workflow types it supports. Legacy histories need no descriptor.
    pub(super) async fn group_policies_supported(
        connection: &mut DB::Connection,
        worker: &DB::Row,
        run_id: &str,
    ) -> Result<bool> {
        let registered = Self::registered_policies(worker)?;
        if super::worker_admission::GROUP_POLICIES.iter().all(|policy| registered.iter().any(|name| name == policy)) {
            return Ok(true);
        }
        let bound = |index: usize| registered.get(index).map_or("", String::as_str);
        Ok(Self::query(DB::UNSUPPORTED_GROUP_POLICY_HISTORY)
            .bind(run_id).bind(bound(0)).bind(bound(1)).bind(bound(2))
            .fetch_optional(&mut *connection).await?
            .is_none())
    }

    /// The explicit policies a run's history records, in canonical order.
    pub(super) async fn recorded_group_policies(connection: &mut DB::Connection, run_id: &str) -> Result<Vec<String>> {
        let mut recorded = BTreeSet::new();
        for row in Self::query(DB::RECORDED_GROUP_POLICIES).bind(run_id).fetch_all(&mut *connection).await? {
            if let Some(policy) = DB::optional_string(&row, "policy")? {
                recorded.insert(policy);
            }
        }
        Ok(super::worker_admission::GROUP_POLICIES.iter()
            .filter(|policy| recorded.contains(**policy)).map(|policy| (*policy).to_owned()).collect())
    }

    /// Explicit policy admission: native must run every policy the batch
    /// records, and the claiming worker's registered descriptor must list it.
    /// Otherwise the whole completion is refused before any write. A policy
    /// is never dropped, downgraded to a legacy group or partially admitted.
    pub(super) async fn guard_parallel_group_policies(
        &self,
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        commands: &[Value],
    ) -> Result<()> {
        let requested: BTreeSet<String> = commands.iter().flat_map(explicit_policies).collect();
        if requested.is_empty() {
            return Ok(());
        }
        if requested.contains("cancel_remaining")
            && commands.iter().any(|command| {
                explicit_policies(command).contains("cancel_remaining")
                    && command["cancellation_policy"] == "wait_cancellation_completed"
            })
        {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "parallel_group_wait_cancellation_unqualified"));
        }
        let worker_id = DB::optional_string(task, "lease_owner")?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "task_not_leased"))?;
        let worker = Self::query("SELECT capability_manifest,status FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(&worker_id).fetch_optional(&mut **tx).await?;
        let registered = match worker {
            Some(worker) if DB::optional_string(&worker, "status")?.is_none_or(|status| status == "active") =>
                Self::registered_policies(&worker)?,
            _ => Vec::new(),
        };
        for policy in super::worker_admission::GROUP_POLICIES.iter().filter(|policy| requested.contains(**policy)) {
            let unsupported_by = if !ADMITTED_POLICIES.contains(policy) {
                "server"
            } else if !registered.iter().any(|name| name == policy) {
                "worker"
            } else {
                continue;
            };
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"reason": "parallel_group_policy_not_supported", "parallel_group_policy": policy,
                    "unsupported_by": unsupported_by, "required_capability": super::worker_admission::PARALLEL_GROUP_POLICIES,
                    "worker_id": worker_id, "recorded": false}),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GroupState {
    /// The workflow waits for more members.
    Open,
    Closed,
    /// A failure or a cancellation has ended the group for the workflow while
    /// members were open. The workflow can go on waiting for one of them by
    /// itself, so the end of each has to wake it.
    Left,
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
    /// `groupCompletedSuccessfully` for each all-of group on a member's path:
    /// Every authored member has completed. A retried child or a reopened
    /// condition retains its original position in the barrier. A `settle`
    /// group (.github#232) closes once every member has any outcome; a
    /// retrying member has none yet. An outer group's steps include those of
    /// its inner groups.
    pub(super) async fn group_state(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        metadata: &Value,
    ) -> Result<GroupState> {
        let Some(path) = metadata["parallel_group_path"].as_array() else {
            return Ok(GroupState::Closed);
        };
        let mut waits = None;
        for group in path.iter().filter(|group| group["parallel_group_mode"] != "select") {
            let (Some(base), Some(size)) = (
                group["parallel_group_base_sequence"].as_i64(),
                group["parallel_group_size"].as_i64(),
            ) else {
                return Ok(GroupState::Closed);
            };
            let last = base + size - 1;
            let settled = group[POLICY] == "settle";
            if group["parallel_group_kind"] == "child" {
                // Use the open-wait index to get a hint, then confirm the
                // authored sequence and status against the authoritative call.
                let pending = Self::query(
                    "SELECT 1 FROM (
                        SELECT workflow_run_id,sequence FROM workflow_run_waits
                        WHERE workflow_run_id=$1 AND status='open' AND kind='child'
                        ORDER BY position LIMIT 1
                    ) w JOIN workflow_child_calls c
                    ON c.parent_workflow_run_id=w.workflow_run_id AND c.sequence=w.sequence
                    WHERE c.sequence>=$2 AND c.sequence<=$3
                    AND c.status IN ('scheduled','started') LIMIT 1",
                )
                .bind(run_id)
                .bind(base)
                .bind(last)
                .fetch_optional(&mut **tx)
                .await?;
                if pending.is_some() {
                    let failed = !settled && Self::query("SELECT 1 FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND status IN ('failed','cancelled','terminated') AND sequence>=$2 AND sequence<=$3 LIMIT 1")
                        .bind(run_id).bind(base).bind(last).fetch_optional(&mut **tx).await?.is_some();
                    return Self::unclosed(tx, run_id, base..=last, failed).await;
                }
            }
            let mut closed = std::collections::BTreeSet::new();
            let mut failed = false;
            for (sql, done, outcome) in [
                (
                    "SELECT sequence,status FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence>=$2 AND sequence<=$3",
                    "fired",
                    &["fired", "cancelled"][..],
                ),
                (
                    "SELECT sequence,status FROM activity_executions WHERE workflow_run_id=$1 AND sequence>=$2 AND sequence<=$3",
                    "completed",
                    &["completed", "failed", "cancelled"][..],
                ),
                (
                    "SELECT sequence,status FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence>=$2 AND sequence<=$3",
                    "completed",
                    &["completed", "failed", "cancelled", "terminated"][..],
                ),
            ] {
                for row in Self::query(sql).bind(run_id).bind(base).bind(last).fetch_all(&mut **tx).await? {
                    let status = DB::string(&row, "status")?;
                    if status == done || settled && outcome.contains(&status.as_str()) {
                        closed.insert(DB::number(&row, "sequence")?);
                    } else if !settled && done == "completed" {
                        // A condition that came true has cancelled its timer.
                        failed |= outcome.contains(&status.as_str());
                    }
                }
            }
            if closed.len() < size as usize && matches!(group["parallel_group_kind"].as_str(), Some("condition" | "mixed")) {
                if waits.is_none() {
                    waits = Some(Self::waits(tx, run_id).await?);
                }
                let history = waits.as_ref().unwrap();
                let mut positions = std::collections::BTreeSet::new();
                for wait in history.conditions.iter().rev() {
                    let Some(opening) = history.condition_opening(&wait.id) else { continue };
                    let Some(member) = opening.payload["parallel_group_path"]
                        .as_array()
                        .and_then(|path| path.iter().find(|member| member["parallel_group_id"] == group["parallel_group_id"]))
                    else { continue };
                    if let Some(index) = member["parallel_group_index"].as_i64().filter(|index| (0..size).contains(index)) {
                        let position = base + index;
                        if positions.insert(position) && (wait.completed() || settled && !wait.is_open()) {
                            closed.insert(position);
                        }
                    }
                }
            }
            if (base..=last).any(|sequence| !closed.contains(&sequence)) {
                return Self::unclosed(tx, run_id, base..=last, failed).await;
            }
        }
        Ok(GroupState::Closed)
    }

    async fn unclosed(tx: &mut Transaction<'_, DB>, run_id: &str, steps: std::ops::RangeInclusive<i64>, failed: bool) -> Result<GroupState> {
        Ok(if failed || Self::cancellation_delivered_within(tx, run_id, steps).await? { GroupState::Left } else { GroupState::Open })
    }
}

#[derive(Clone, Default)]
#[cfg_attr(debug_assertions, derive(PartialEq, Debug))]
pub(super) struct AllHistory {
    groups: BTreeMap<String, Group>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CancellationSibling {
    pub(super) index: usize,
    pub(super) sequence: i64,
    pub(super) metadata: Value,
    pub(super) kind: &'static str,
    pub(super) identity: String,
}

#[derive(Clone)]
#[cfg_attr(debug_assertions, derive(PartialEq, Debug))]
struct Group {
    size: usize,
    indices: BTreeSet<usize>,
    members: BTreeMap<String, Member>,
    terminal_count: usize,
    completed_activities: usize,
    failed: bool,
}

#[derive(Clone)]
#[cfg_attr(debug_assertions, derive(PartialEq, Debug))]
struct Member {
    metadata: Value,
    kind: &'static str,
    sequence: i64,
    terminal: bool,
    can_cancel: bool,
}

impl AllHistory {
    /// Rebuild the authored barriers and identify events that can wake them.
    /// A child cancellation qualifies only at the first terminal error.
    pub(super) fn group_wake(&mut self, event: &str, payload: &Value) -> Result<bool> {
        let kind = match event {
            "ActivityScheduled" | "ActivityCompleted" | "ActivityFailed" | "ActivityCancelled" | "ActivityTimedOut" => "activity",
            "ChildWorkflowScheduled" | "ChildRunCompleted" | "ChildRunFailed" | "ChildRunCancelled" | "ChildRunTerminated" => "child",
            _ => return Ok(false),
        };
        if payload.get("parallel_group_id").is_none() {
            return Ok(false);
        }
        let metadata = super::selections::metadata(payload, kind)?;
        if !records_member_wake(&metadata, kind) {
            return Ok(false);
        }
        let closes = metadata["parallel_group_path"].as_array().unwrap().iter().all(|frame| {
            self.groups.get(frame["parallel_group_id"].as_str().unwrap()).is_some_and(|group| match event {
                "ActivityCompleted" => group.completed_activities + 1 == group.size,
                "ActivityFailed" | "ActivityTimedOut" | "ChildRunCancelled" => group.members.len() == group.size && !group.failed,
                _ => false,
            })
        });
        if !self.apply(event, payload) {
            return Err(invalid());
        }
        Ok(closes)
    }

    /// The index of this failed member, and the siblings that end with it. None
    /// if the group has failed before: read it as it was immediately before the
    /// failure. The earliest failure owns the enclosing uniform group, including
    /// any inner group.
    pub(super) fn cancel_remaining_plan(&self, metadata: &Value) -> Option<(usize, Vec<CancellationSibling>)> {
        let entry = cancel_remaining_frame(metadata)?;
        let group_id = entry["parallel_group_id"].as_str()?;
        let group = self.groups.get(group_id)?;
        if group.failed {
            return None;
        }
        let failed_member_index = group_index(entry)?;
        let mut siblings = Vec::new();
        for (identity, member) in &group.members {
            if member.terminal || !member.can_cancel {
                continue;
            }
            let index = member.metadata["parallel_group_path"]
                .as_array()
                .and_then(|path| path.iter().find(|entry| entry["parallel_group_id"] == group_id))
                .and_then(group_index)?;
            if index != failed_member_index {
                siblings.push(CancellationSibling {
                    index,
                    sequence: member.sequence,
                    metadata: member.metadata.clone(),
                    kind: member.kind,
                    identity: identity.clone(),
                });
            }
        }
        siblings.sort_unstable_by_key(|sibling| sibling.index);
        Some((failed_member_index, siblings))
    }

    pub(super) fn apply(&mut self, event: &str, payload: &Value) -> bool {
        // A grouped condition's timeout timer belongs to its condition member:
        // only its firing resolves that member (Core `waitCompletedSuccessfully`).
        if event.starts_with("Timer") && payload["timer_kind"] == "signal_timeout" {
            return true;
        }
        let condition_timer = event.starts_with("Timer") && payload["timer_kind"] == "condition_timeout";
        if condition_timer && event != "TimerFired" {
            return true;
        }
        let (kind, key) = if condition_timer || event.starts_with("ConditionWait") {
            ("condition", "condition_wait_id")
        } else if event.starts_with("Activity") {
            ("activity", "activity_execution_id")
        } else if event.starts_with("Timer") {
            ("timer", "timer_id")
        } else if event.starts_with("Child") {
            ("child", "child_call_id")
        } else {
            return true;
        };
        let Ok(metadata) = super::selections::metadata(payload, kind) else {
            return false;
        };
        if metadata.get("parallel_group_id").is_none() || super::selections::is_selection(&metadata)
        {
            return true;
        }
        let mut seen = BTreeSet::new();
        for group in metadata["parallel_group_path"].as_array().unwrap() {
            if seen.insert(group["parallel_group_id"].as_str().unwrap())
                && !self.apply_member(event, payload, &metadata, group, (kind, key))
            {
                return false;
            }
        }
        true
    }

    fn apply_member(
        &mut self,
        event: &str,
        payload: &Value,
        metadata: &Value,
        entry: &Value,
        (kind, key): (&'static str, &str),
    ) -> bool {
        let Some(identity) = payload[key].as_str().filter(|id| !id.is_empty()) else {
            return false;
        };
        let group_id = entry["parallel_group_id"].as_str().unwrap().to_owned();
        let index = entry["parallel_group_index"].as_u64().unwrap() as usize;
        let size = entry["parallel_group_size"].as_u64().unwrap() as usize;
        let Some(sequence) = payload["sequence"].as_i64() else {
            return false;
        };
        if matches!(
            event,
            "ActivityScheduled" | "TimerScheduled" | "ChildWorkflowScheduled" | "ConditionWaitOpened"
        ) {
            let position = entry["parallel_group_base_sequence"].as_i64().unwrap() + index as i64;
            if sequence != position {
                return false;
            }
            let group = self.groups.entry(group_id).or_insert_with(|| Group {
                size,
                indices: BTreeSet::new(),
                members: BTreeMap::new(),
                terminal_count: 0,
                completed_activities: 0,
                failed: false,
            });
            if group.size != size
                || group.members.contains_key(identity)
                || !group.indices.insert(index)
            {
                return false;
            }
            group.members.insert(
                identity.into(),
                Member {
                    metadata: metadata.clone(),
                    kind,
                    sequence,
                    terminal: false,
                    can_cancel: cancellable_member(kind, payload),
                },
            );
            return true;
        }
        let Some(group) = self.groups.get_mut(&group_id) else {
            return false;
        };
        let Some(member) = group.members.get_mut(identity) else {
            return false;
        };
        if group.size != size
            || member.terminal
            || member.metadata != *metadata
            || member.kind != kind
            || member.sequence != sequence
        {
            return false;
        }
        if matches!(
            event,
            "ActivityCompleted"
                | "ActivityFailed"
                | "ActivityTimedOut"
                | "ActivityCancelled"
                | "TimerFired"
                | "TimerCancelled"
                | "ChildRunCompleted"
                | "ChildRunFailed"
                | "ChildRunCancelled"
                | "ChildRunTerminated"
                | "ConditionWaitSatisfied"
                | "ConditionWaitTimedOut"
                | "ConditionWaitCancelled"
        ) {
            member.terminal = true;
            group.failed |= matches!(event, "ActivityFailed" | "ActivityTimedOut"
                | "ChildRunFailed" | "ChildRunCancelled" | "ChildRunTerminated");
            group.terminal_count += 1;
            group.completed_activities += usize::from(event == "ActivityCompleted");
            if group.terminal_count == size {
                self.groups.remove(&group_id);
            }
        }
        true
    }
}

pub(super) fn cancel_remaining_frame(metadata: &Value) -> Option<&Value> {
    metadata["parallel_group_path"].as_array()?.first().filter(|entry| entry[POLICY] == "cancel_remaining")
}

fn group_index(entry: &Value) -> Option<usize> {
    entry["parallel_group_index"].as_u64().and_then(|index| usize::try_from(index).ok())
}

fn cancellable_member(kind: &str, payload: &Value) -> bool {
    match kind {
        "activity" => payload["activity"]["cancellation_policy"].as_str().unwrap_or("try_cancel") == "try_cancel",
        "child" => payload["cancellation_policy"] == "try_cancel",
        "timer" | "condition" => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_remaining_vectors_choose_only_open_cancellable_siblings_in_member_order() {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../tests/Fixtures/parallel-group-policy-fixtures-v1.json"
        )).unwrap();
        let mut checked = 0;
        for case in fixtures["cases"].as_array().unwrap() {
            if !case["id"].as_str().unwrap().starts_with("cancel-remaining-") {
                continue;
            }
            let expected = &case["expected"];
            let mut history = AllHistory::default();
            for event in case["history"].as_array().unwrap() {
                let sequence = &event["sequence"];
                let payload = &event["payload"];
                if sequence == &expected["failure_event_sequence"] {
                    let Some((failed_member_index, siblings)) = history.cancel_remaining_plan(payload) else {
                        panic!("expected the first failure in {}", case["id"]);
                    };
                    assert_eq!(json!(failed_member_index), expected["failure_member_index"], "{}", case["id"]);
                    let targets: Vec<_> = siblings.iter()
                        .map(|sibling| json!({"member_index": sibling.index, "sequence": sibling.sequence}))
                        .collect();
                    assert_eq!(json!(targets), expected["cancellation_requests"], "{}", case["id"]);
                    checked += 1;
                }
                if expected["late_sibling_event_sequences"].as_array().is_some_and(|late| late.contains(sequence)) {
                    assert_eq!(history.cancel_remaining_plan(payload), None, "{}", case["id"]);
                }
                assert!(history.apply(event["event_type"].as_str().unwrap(), payload), "{event}");
            }
        }
        assert!(checked >= 8, "the current shared corpus has at least eight producer cases");
    }

    fn frame(base: i64, size: i64, index: i64, policy: Option<Value>) -> Value {
        let mut frame = json!({"parallel_group_id":format!("parallel-activities:{base}:{size}"),
            "parallel_group_kind":"activity","parallel_group_base_sequence":base,"parallel_group_size":size,
            "parallel_group_index":index});
        if let Some(policy) = policy {
            frame[POLICY] = policy;
        }
        frame
    }

    fn command(path: Vec<Value>) -> Value {
        let mut command = path.last().unwrap().clone();
        command["parallel_group_path"] = json!(path);
        command
    }

    #[test]
    fn an_explicit_policy_is_kept_in_every_frame_and_after_the_path() {
        for policy in super::super::worker_admission::GROUP_POLICIES {
            let recorded = metadata(&command(vec![frame(1, 2, 1, Some(json!(policy)))]), "activity").unwrap();
            assert_eq!(recorded[POLICY], *policy);
            assert_eq!(recorded["parallel_group_path"][0][POLICY], *policy);
            let keys: Vec<_> = recorded.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(keys.last(), Some(&POLICY), "{recorded}");
            assert_eq!(keys[keys.len() - 2], "parallel_group_path", "{recorded}");
        }
        // Absence stays absence.
        let legacy = metadata(&command(vec![frame(1, 2, 0, None)]), "activity").unwrap();
        assert!(legacy.get(POLICY).is_none() && legacy["parallel_group_path"][0].get(POLICY).is_none());
        let nested = metadata(&command(vec![frame(1, 3, 1, Some(json!("propagate"))),
            frame(1, 2, 1, Some(json!("propagate")))]), "activity").unwrap();
        assert_eq!(nested["parallel_group_path"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn malformed_mismatched_or_mixed_policies_are_refused() {
        for policy in [Value::Null, json!(""), json!("best_effort"), json!("Propagate"), json!(1), json!(["propagate"])] {
            assert!(metadata(&command(vec![frame(1, 2, 0, Some(policy.clone()))]), "activity").is_err(), "{policy}");
        }
        let mut flattened_only = command(vec![frame(1, 2, 0, None)]);
        flattened_only[POLICY] = json!("propagate");
        let mut frame_only = command(vec![frame(1, 2, 0, Some(json!("propagate")))]);
        frame_only.as_object_mut().unwrap().remove(POLICY);
        let mut different = command(vec![frame(1, 2, 0, Some(json!("propagate")))]);
        different[POLICY] = json!("settle");
        for refused in [flattened_only, frame_only, different,
            command(vec![frame(1, 3, 0, Some(json!("propagate"))), frame(1, 2, 0, None)]),
            command(vec![frame(1, 3, 0, None), frame(1, 2, 0, Some(json!("propagate")))]),
            command(vec![frame(1, 3, 0, Some(json!("settle"))), frame(1, 2, 0, Some(json!("propagate")))])]
        {
            assert!(metadata(&refused, "activity").is_err(), "{refused}");
        }
        // A policy needs a group.
        assert!(super::super::selections::metadata(&json!({(POLICY): "propagate"}), "activity").is_err());
    }

    #[test]
    fn a_batch_refuses_members_that_disagree_on_the_policy() {
        let member = |index: i64, policy: Option<&str>| {
            let mut command = command(vec![frame(1, 2, index, policy.map(|policy| json!(policy)))]);
            command["type"] = json!("schedule_activity");
            command
        };
        assert!(validate_batch(&[member(0, Some("propagate")), member(1, Some("propagate"))]).is_ok());
        for (first, second) in [(Some("propagate"), None), (None, Some("propagate")), (Some("propagate"), Some("settle"))] {
            assert!(validate_batch(&[member(0, first), member(1, second)]).is_err(), "{first:?} {second:?}");
        }
        let explicit = member(0, Some("propagate"));
        assert_eq!(explicit_policies(&explicit), BTreeSet::from(["propagate".to_owned()]));
        assert!(explicit_policies(&member(0, None)).is_empty());
    }

    #[test]
    fn nested_child_only_barriers_are_admitted_while_mixed_inside_child_is_refused() {
        let child_frame = |kind: &str, base: i64, size: i64, index: i64| {
            let prefix = if kind == "child" { "parallel-children" } else { "parallel-calls" };
            json!({"parallel_group_id": format!("{prefix}:{base}:{size}"),
                "parallel_group_kind": kind, "parallel_group_base_sequence": base,
                "parallel_group_size": size, "parallel_group_index": index})
        };
        let nested_children = command(vec![
            child_frame("child", 1, 3, 1),
            child_frame("child", 2, 2, 0),
        ]);
        let admitted = metadata(&nested_children, "child").unwrap();
        assert_eq!(admitted["parallel_group_path"].as_array().unwrap().len(), 2);

        let mixed_inside_child = command(vec![
            child_frame("child", 1, 3, 1),
            child_frame("mixed", 2, 2, 0),
        ]);
        assert!(metadata(&mixed_inside_child, "child").is_err());
    }
}
