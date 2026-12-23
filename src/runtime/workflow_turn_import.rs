//! Portable logical-turn data is validated independently of physical attempts.
//! The importer writes it in the same transition as the run and history.
use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use super::{Result, json_body, sdk_behavior_flags, transaction::Transaction, workflow_turns::{
    CHILD_RESUME_EVENT, GROUP_INPUT_AUTHORING, GroupWakeEvent, GroupWakeInput, Mode,
    PortableGroupWakes, PortableOpenTurn, child_result_in_turn_gap, child_terminal_kind,
    is_command_outcome, plain_child_resume_matches,
}};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Turn {
    pub(super) turn_sequence: i64,
    pub(super) history_start_sequence: i64,
    pub(super) history_end_sequence: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Application {
    pub(super) history_sequence: i64,
    pub(super) turn_sequence: i64,
}

pub(super) struct Projection {
    pub(super) turns: Vec<Turn>,
    pub(super) inputs: Vec<Application>,
    pub(super) open: Option<PortableOpenTurn>,
    pub(super) markers: Vec<StagedMarker>,
    pub(super) group_wakes: BTreeMap<String, Vec<GroupWakeInput>>,
    pub(super) first_group_authoring: Option<i64>,
}

pub(super) struct StagedMarker {
    pub(super) event_id: String,
    pub(super) change_id: String,
    pub(super) version: i64,
}

pub(super) struct Invalid {
    pub(super) rule: &'static str,
    pub(super) message: &'static str,
}

fn invalid(rule: &'static str, message: &'static str) -> Invalid {
    Invalid { rule, message }
}

fn validate_sdk_behavior_flag_activations(history: &[Value], turns: &[Turn]) -> std::result::Result<(), Invalid> {
    let bad_flags = || invalid(
        "turns.invalid_sdk_behavior_flags",
        "SDK behavior flag additions must be unique and committed within their recorded logical turn.",
    );
    let mut activated = BTreeSet::new();
    let mut activation_turns = BTreeSet::new();
    let mut terminal = false;
    for event in history {
        terminal |= matches!(event["type"].as_str(), Some("WorkflowCompleted" | "WorkflowFailed" | "WorkflowTimedOut"
            | "WorkflowCancelled" | "WorkflowTerminated" | "WorkflowContinuedAsNew"));
        if event["type"] != sdk_behavior_flags::ACTIVATED {
            continue;
        }
        let position = event["sequence"].as_i64().ok_or_else(bad_flags)?;
        let payload = &event["payload"];
        let ordinal = payload["turn_sequence"].as_i64().ok_or_else(bad_flags)?;
        let turn = ordinal.checked_sub(1).and_then(|index| usize::try_from(index).ok())
            .and_then(|index| turns.get(index)).ok_or_else(bad_flags)?;
        if terminal || payload["schema_version"] != 1
            || payload["effective_history_sequence"] != position
            || position <= turn.history_start_sequence
            || !turn.history_end_sequence.is_some_and(|end| position <= end)
            || !activation_turns.insert(ordinal)
        {
            return Err(bad_flags());
        }

        let flags = sdk_behavior_flags::ids(&payload["added_sdk_behavior_flags"])
            .filter(|flags| !flags.is_empty()).ok_or_else(bad_flags)?;
        for id in flags {
            if !activated.insert(id) {
                return Err(bad_flags());
            }
        }
    }
    Ok(())
}

impl Projection {
    pub(super) fn parse(body: &[u8], mode: Mode) -> std::result::Result<Self, Invalid> {
        let child_inputs_enabled = mode.records_child_inputs();
        let raw: Value = json_body::from_slice(body)
            .map_err(|_| invalid("turns.invalid_bundle", "The portable bundle must be a JSON object."))?;
        let bundle = raw.get("bundle").filter(|bundle| bundle.is_object()).unwrap_or(&raw);
        let bad_turns = || invalid("turns.invalid_records", "The logical turns must contain consecutive ordinals and valid history cuts.");
        let raw_turns = bundle["workflow_task_turns"].as_array().ok_or_else(bad_turns)?;
        if raw_turns.iter().any(|turn| turn.get("history_end_sequence").is_none()) {
            return Err(bad_turns());
        }
        let turns: Vec<Turn> = serde_json::from_value(bundle["workflow_task_turns"].clone()).map_err(|_| bad_turns())?;
        let inputs: Vec<Application> = serde_json::from_value(bundle["workflow_task_turn_inputs"].clone())
            .map_err(|_| invalid("turns.invalid_inputs", "The committed workflow input references must be an array of positions and turn ordinals."))?;

        let bad_history = || invalid("turns.incomplete_history", "A portable import needs every original event through the recorded history head.");
        let head = bundle["workflow"]["last_history_sequence"].as_i64().ok_or_else(bad_history)?;
        let history = bundle["history_events"].as_array().ok_or_else(bad_history)?;
        if head <= 0 || history.len() as i64 != head || bundle["workflow"]["details_state"] == "pruned" {
            return Err(bad_history());
        }
        for (index, event) in history.iter().enumerate() {
            if event["sequence"].as_i64() != Some(index as i64 + 1)
                || !event["type"].as_str().is_some_and(|kind| super::workflow_import::HISTORY_EVENT_TYPES.contains(&kind))
                || !event["id"].as_str().is_some_and(|id| !id.is_empty())
            {
                return Err(bad_history());
            }
        }
        let mut previous_end = 0;
        for (index, turn) in turns.iter().enumerate() {
            if turn.turn_sequence != index as i64 + 1
                || turn.history_start_sequence < previous_end
                || turn.history_start_sequence > head
                || turn.history_end_sequence.is_some_and(|end| end < turn.history_start_sequence || end > head)
                || turn.history_end_sequence.is_none() && index + 1 != turns.len()
            {
                return Err(bad_turns());
            }
            previous_end = turn.history_end_sequence.unwrap_or(head);
        }
        let bad_open = || invalid("turns.invalid_open_turn", "An open turn needs its portable writer and frozen decisions.");
        let open: Option<PortableOpenTurn> = bundle.get("workflow_task_open_turn").cloned()
            .map(serde_json::from_value).transpose().map_err(|_| bad_open())?;
        let tail = turns.last().filter(|turn| turn.history_end_sequence.is_none());
        if tail.map(|turn| turn.turn_sequence) != open.as_ref().map(|open| open.turn_sequence) {
            return Err(bad_open());
        }
        let tasks = bundle["tasks"].as_array().ok_or_else(bad_open)?;
        if let Some(open) = &open {
            let terminal = bundle["history_complete"] == true;
            if open.workflow_task_id.is_empty()
                || tasks.iter().filter(|task| task["id"] == open.workflow_task_id
                    && task["type"] == "workflow"
                    && (task["status"] == "ready" || terminal && matches!(task["status"].as_str(), Some("cancelled" | "completed" | "failed"))))
                    .count() != 1
                || open.staged_patch_states.iter().any(|(id, state)| id.is_empty()
                    || super::workflow_turns::trim_change_id(id) != id
                    || !matches!(state.as_str(), "active" | "inactive" | "unready"))
            {
                return Err(bad_open());
            }
        } else if turns.is_empty() && !tasks.iter().any(|task| task["type"] == "workflow"
            && (task["status"] == "ready" || bundle["history_complete"] == true))
        {
            return Err(bad_open());
        }
        let mut child_tasks = tasks.iter().filter(|task| task["payload"].get(CHILD_RESUME_EVENT).is_some()).peekable();
        if child_tasks.peek().is_some() {
            if !child_inputs_enabled {
                return Err(child_inputs_unavailable());
            }
            let events_by_id: BTreeMap<_, _> = history.iter().filter_map(|event| {
                Some((event["id"].as_str()?, event))
            }).collect();
            let invalid_task = || invalid("turns.invalid_child_resume", "A child resume task must name its own plain terminal child event.");
            for task in child_tasks {
                let payload = &task["payload"];
                let event = payload[CHILD_RESUME_EVENT].as_str()
                    .and_then(|id| events_by_id.get(id)).ok_or_else(invalid_task)?;
                let kind = event["type"].as_str().and_then(child_terminal_kind).ok_or_else(invalid_task)?;
                if task["type"] != "workflow" || !plain_child_resume_matches(payload, kind, &event["payload"]) {
                    return Err(invalid_task());
                }
                if task["status"] == "ready" {
                    let (previous_end, start) = match open.as_ref().filter(|open| task["id"] == open.workflow_task_id) {
                        Some(_) => (turns.iter().rev().nth(1).and_then(|turn| turn.history_end_sequence),
                            tail.expect("validated open turn").history_start_sequence),
                        None if open.is_none() => (turns.last().and_then(|turn| turn.history_end_sequence), head),
                        None => return Err(invalid_task()),
                    };
                    if !child_result_in_turn_gap(event["sequence"].as_i64().expect("validated sequence"), previous_end, start) {
                        return Err(invalid_task());
                    }
                }
            }
        }

        let unavailable = || invalid("turns.group_input_authoring_unavailable",
            "A grouped input requirement must belong to the first supported grouped schedule.");
        let grouped = |event: &Value| event["payload"].get("parallel_group_id").is_some()
            || event["payload"]["parallel_group_path"].as_array().is_some_and(|path| !path.is_empty());
        let unmarked_fixture_import = mode.accepts_unmarked_group_input_imports();
        let mut seen_grouped_schedule = false;
        let mut first_group_authoring = None;
        for event in history {
            let kind = match event["type"].as_str() {
                Some("ActivityScheduled") => Some("activity"),
                Some("ChildWorkflowScheduled") => Some("child"),
                _ => None,
            };
            if let Some(marker) = event["payload"].get(GROUP_INPUT_AUTHORING) {
                let kind = kind.ok_or_else(unavailable)?;
                let sequence = event["sequence"].as_i64().expect("checked history sequence");
                let authoring_turn = turns.partition_point(|turn| turn.history_start_sequence < sequence)
                    .checked_sub(1).and_then(|index| turns.get(index));
                if !mode.accepts_group_input_requirements() || marker.as_bool() != Some(true)
                    || seen_grouped_schedule && !unmarked_fixture_import
                    || !super::all_groups::records_member_wake(&event["payload"], kind)
                    || !authoring_turn.is_some_and(|turn| sequence <= turn.history_end_sequence.unwrap_or(head))
                {
                    return Err(unavailable());
                }
                first_group_authoring.get_or_insert(sequence);
            }
            seen_grouped_schedule |= kind.is_some() && grouped(event);
        }
        let group_wakes_enabled = first_group_authoring.is_some() || unmarked_fixture_import;

        let bad_input = || invalid("turns.invalid_input_reference", "Each committed input must identify one outcome in its applying turn's history.");
        let bad_wake = || invalid("turns.invalid_group_wake", "Each pending group wake must identify a closing outcome on its ready workflow task.");
        let pending_wakes: Option<Vec<PortableGroupWakes>> = bundle.get("workflow_task_group_wakes").cloned()
            .map(serde_json::from_value).transpose().map_err(|_| bad_wake())?;
        if pending_wakes.as_ref().is_some_and(|wakes| !group_wakes_enabled || wakes.is_empty() || bundle["history_complete"] == true) {
            return Err(bad_wake());
        }
        let mut anchors = BTreeSet::new();
        if group_wakes_enabled && (pending_wakes.is_some() || inputs.iter().any(|input| {
            input.history_sequence > 0 && input.history_sequence <= head
                && grouped(&history[input.history_sequence as usize - 1])
        })) {
            let mut all = super::all_groups::AllHistory::default();
            for (index, event) in history.iter().enumerate() {
                let kind = event["type"].as_str().expect("checked event type");
                if all.group_wake(kind, &event["payload"]).map_err(|_| bad_input())? {
                    anchors.insert(index as i64 + 1);
                }
            }
        }

        let mut previous_input = 0;
        for input in &inputs {
            let turn = input.turn_sequence.checked_sub(1).and_then(|index| usize::try_from(index).ok())
                .and_then(|index| turns.get(index)).ok_or_else(bad_input)?;
            if input.history_sequence <= previous_input || input.history_sequence > turn.history_end_sequence.unwrap_or(head) {
                return Err(bad_input());
            }
            let event = &history[input.history_sequence as usize - 1];
            if event["type"].as_str().and_then(child_terminal_kind).is_some() && !grouped(event) {
                if !child_inputs_enabled {
                    return Err(child_inputs_unavailable());
                }
                let previous_end = input.turn_sequence.checked_sub(2).and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| turns.get(index)).and_then(|turn| turn.history_end_sequence);
                if !child_result_in_turn_gap(input.history_sequence, previous_end, turn.history_start_sequence) {
                    return Err(bad_input());
                }
                previous_input = input.history_sequence;
                continue;
            }
            // Server #1906: a command outcome is read by the first turn
            // starting at or after it, after the previous turn's start.
            // Readers negotiate it on the target before they can replay it.
            if event["type"].as_str().is_some_and(is_command_outcome) {
                let previous_start = input.turn_sequence.checked_sub(2).and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| turns.get(index)).map(|turn| turn.history_start_sequence);
                if !previous_start.is_some_and(|start| start < input.history_sequence)
                    || input.history_sequence > turn.history_start_sequence
                {
                    return Err(bad_input());
                }
                previous_input = input.history_sequence;
                continue;
            }
            let (kind, earlier) = match event["type"].as_str() {
                Some(kind @ ("TimerFired" | "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ChildRunCancelled")) => (kind, true),
                Some(kind @ ("SignalApplied" | "ConditionWaitSatisfied" | "ConditionWaitTimedOut" | "UpdateCompleted" | "UpdateApplied")) => (kind, false),
                _ => return Err(bad_input()),
            };
            if (input.history_sequence <= turn.history_start_sequence) != earlier
                || kind == "TimerFired" && super::wait_timeouts::uses_condition_input_order(&event["payload"])
                || matches!(kind, "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ChildRunCancelled")
                    && grouped(event) && !anchors.remove(&input.history_sequence)
            {
                return Err(bad_input());
            }
            previous_input = input.history_sequence;
        }

        let mut group_wakes = BTreeMap::new();
        for wake in pending_wakes.into_iter().flatten() {
            let task_id = wake.workflow_task_id;
            let owns_turn = open.as_ref().is_some_and(|open| open.workflow_task_id == task_id);
            let cutoff = if owns_turn { tail.expect("checked open turn").history_start_sequence } else { head };
            if task_id.is_empty() || wake.history_sequences.is_empty()
                || tasks.iter().filter(|task| task["id"] == task_id).count() != 1
                || !tasks.iter().any(|task| task["id"] == task_id && task["type"] == "workflow" && task["status"] == "ready"
                    && (task["payload"].is_object() || task["payload"].as_array().is_some_and(Vec::is_empty)))
                || wake.history_sequences.windows(2).any(|pair| pair[0] >= pair[1])
                || group_wakes.contains_key(&task_id)
            {
                return Err(bad_wake());
            }
            let wakes = wake.history_sequences.into_iter().map(|history_sequence| {
                if history_sequence > cutoff || !anchors.remove(&history_sequence) {
                    return Err(bad_wake());
                }
                let event = &history[history_sequence as usize - 1];
                let kind = event["type"].as_str().and_then(GroupWakeEvent::from_history).ok_or_else(bad_wake)?;
                Ok(GroupWakeInput {
                    event_id: event["id"].as_str().expect("checked event id").to_owned(),
                    history_sequence,
                    event_type: kind,
                })
            }).collect::<std::result::Result<_, _>>()?;
            group_wakes.insert(task_id, wakes);
        }

        let mut markers = Vec::new();
        let mut marker_ids = BTreeSet::new();
        for event in history.iter().filter(|event| event["payload"]["staged_workflow_patch"] == true) {
            let bad_marker = || invalid("turns.invalid_staged_marker", "A staged marker must carry a unique change ID, its recorded decision and a committed history position.");
            let sequence = event["sequence"].as_i64().expect("checked event position");
            let turn = turns.partition_point(|turn| turn.history_start_sequence < sequence)
                .checked_sub(1).and_then(|index| turns.get(index)).ok_or_else(bad_marker)?;
            let payload = &event["payload"];
            let change_id = payload["change_id"].as_str().filter(|id| !id.is_empty() && super::workflow_turns::trim_change_id(id) == *id).ok_or_else(bad_marker)?;
            let version = payload["version"].as_i64().filter(|version| matches!(version, -1 | 1)).ok_or_else(bad_marker)?;
            if event["type"] != "VersionMarkerRecorded" || sequence > turn.history_end_sequence.unwrap_or(head)
                || payload["min_supported"] != -1 || payload["max_supported"] != 1 || !marker_ids.insert(change_id)
            {
                return Err(bad_marker());
            }
            markers.push(StagedMarker {
                event_id: event["id"].as_str().expect("checked event id").to_owned(),
                change_id: change_id.to_owned(),
                version,
            });
        }
        validate_sdk_behavior_flag_activations(history, &turns)?;
        let digest = bundle["dedupe_key"].as_str().and_then(|key| key.rsplit_once(":turns:"));
        if !digest.is_some_and(|(_, digest)| super::history_export::is_turn_projection_digest(bundle, digest)) {
            return Err(invalid("turns.dedupe_mismatch", "The deduplication key must bind the logical turns and their input references."));
        }
        if bundle["redaction"]["applied"] == true || bundle["redaction"]["paths"].as_array().is_some_and(|paths| !paths.is_empty()) {
            return Err(invalid("bundle.redacted_payloads", "A runnable history import requires its original payloads."));
        }
        Ok(Self { turns, inputs, open, markers, group_wakes, first_group_authoring })
    }
}

fn child_inputs_unavailable() -> Invalid {
    invalid("turns.child_inputs_unavailable", "This target does not support runnable plain child input applications.")
}

store_methods! {
    pub(super) async fn restore_workflow_turns(
        tx: &mut Transaction<'_, DB>, run_id: &str, projection: &Projection,
    ) -> Result<()> {
        for turn in &projection.turns {
            let open = projection.open.as_ref().filter(|open| open.turn_sequence == turn.turn_sequence);
            let states = open.map(|open| serde_json::to_value(&open.staged_patch_states)).transpose()?;
            Self::query("INSERT INTO dw_workflow_turns(workflow_run_id,turn_sequence,history_start_sequence,history_end_sequence,writing_task_id,open_guard,staged_patch_states)
                VALUES ($1,$2,$3,NULLIF($4,-1),$5,NULLIF($6,0),$7)")
                .bind(run_id).bind(turn.turn_sequence).bind(turn.history_start_sequence).bind(turn.history_end_sequence.unwrap_or(-1))
                .bind(open.map(|open| open.workflow_task_id.as_str())).bind(i64::from(open.is_some()))
                .bind(states.as_ref().map(DB::document)).execute(&mut **tx).await?;
        }
        let mut ordinals = BTreeMap::new();
        for input in &projection.inputs {
            let ordinal = ordinals.entry(input.turn_sequence).or_insert(0i64);
            *ordinal += 1;
            Self::query("INSERT INTO dw_workflow_turn_inputs(workflow_run_id,history_sequence,turn_sequence,application_ordinal) VALUES ($1,$2,$3,$4)")
                .bind(run_id).bind(input.history_sequence).bind(input.turn_sequence).bind(*ordinal)
                .execute(&mut **tx).await?;
        }
        for marker in &projection.markers {
            Self::bind_staged_patch_marker(tx, run_id, &marker.event_id, &marker.change_id, marker.version).await?;
        }
        if let Some(sequence) = projection.first_group_authoring {
            Self::record_group_input_requirement(tx, run_id, sequence).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turn(ordinal: i64, start: i64, end: Option<i64>) -> Turn {
        Turn {
            turn_sequence: ordinal,
            history_start_sequence: start,
            history_end_sequence: end,
        }
    }

    fn activation(position: i64, ordinal: i64, flags: Value) -> Value {
        json!({
            "type": sdk_behavior_flags::ACTIVATED,
            "sequence": position,
            "payload": {
                "schema_version": 1,
                "turn_sequence": ordinal,
                "effective_history_sequence": position,
                "added_sdk_behavior_flags": flags,
            }
        })
    }

    #[test]
    fn accepts_additions_at_their_recorded_positions_in_closed_turns() {
        let turns = [turn(1, 2, Some(5)), turn(2, 7, Some(10)), turn(3, 12, None)];
        let history = [
            activation(4, 1, json!(["go.selector-order"])),
            activation(10, 2, json!(["go.child-cancellation-order"])),
        ];

        assert!(validate_sdk_behavior_flag_activations(&history, &turns).is_ok());
    }

    #[test]
    fn refuses_uncommitted_misplaced_and_invalid_activations() {
        let turns = [turn(1, 2, Some(5)), turn(2, 7, Some(10)), turn(3, 12, None)];
        let mut incorrect_position = activation(4, 1, json!(["go.selector-order"]));
        incorrect_position["payload"]["effective_history_sequence"] = json!(5);
        let mut unsupported_schema = activation(4, 1, json!(["go.selector-order"]));
        unsupported_schema["payload"]["schema_version"] = json!(2);
        for event in [
            activation(13, 3, json!(["go.selector-order"])),
            activation(2, 1, json!(["go.selector-order"])),
            activation(6, 1, json!(["go.selector-order"])),
            activation(4, 4, json!(["go.selector-order"])),
            activation(4, 1, json!([])),
            activation(4, 1, json!([" "])),
            activation(4, 1, json!([5])),
            incorrect_position,
            unsupported_schema,
        ] {
            assert!(validate_sdk_behavior_flag_activations(&[event], &turns).is_err());
        }
    }

    #[test]
    fn refuses_a_duplicate_flag_or_a_second_activation_in_the_same_turn() {
        let turns = [turn(1, 2, Some(6)), turn(2, 7, Some(10))];
        let first = activation(4, 1, json!(["go.selector-order"]));
        let duplicate = activation(9, 2, json!(["go.selector-order"]));
        let same_turn = activation(5, 1, json!(["go.child-cancellation-order"]));

        assert!(validate_sdk_behavior_flag_activations(&[first.clone(), duplicate], &turns).is_err());
        assert!(validate_sdk_behavior_flag_activations(&[first, same_turn], &turns).is_err());
    }

    #[test]
    fn refuses_an_activation_after_the_terminal_event() {
        let turns = [turn(1, 2, Some(5))];
        let terminal = json!({"type":"WorkflowCompleted","sequence":4});
        let added = activation(5, 1, json!(["go.selector-order"]));
        assert!(validate_sdk_behavior_flag_activations(&[terminal, added], &turns).is_err());
    }
}
