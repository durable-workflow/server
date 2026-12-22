//! Which open runs an embedded v2 import accepts (Server #2037).
//!
//! A run that is still open must be able to continue here. The import once
//! accepted every open run it could store, and many of them could then never
//! continue. So it accepts only what has been shown to finish: real exports
//! of each accepted state, from Workflow 2.52.0, are imported and run to
//! completion (`tests/execution/workflow_import_open_runs.rs`). Anything
//! else is refused, with the rule that names it. An open run whose history
//! holds an event type or a state nobody has shown to finish is refused too.
//!
//! Every check here runs in `eligibility`, so a dry run and an import answer
//! alike. A closed run never continues, so none of this applies to it.
use super::php_value::Php;
use super::workflow_import::{finding, int, list, text};
use serde_json::Value;

/// The history events an open run may hold.
const EVENT_TYPES: &[&str] = &[
    "StartAccepted", "WorkflowStarted", "ActivityScheduled", "ActivityStarted", "ActivityHeartbeatRecorded",
    "ActivityRetryScheduled", "ActivityCompleted", "ActivityFailed", "FailureHandled", "TimerScheduled", "TimerFired",
    "TimerCancelled",
    "SignalWaitOpened", "SignalReceived", "SignalApplied", "UpdateAccepted", "UpdateApplied", "UpdateCompleted",
    "MessageCursorAdvanced", "SideEffectRecorded", "VersionMarkerRecorded", "MemoUpserted", "SearchAttributesUpserted",
    "CooperativeCancellationRequested",
];

/// What to do with a run this Server doesn't accept.
const REMEDY: &str = "Let the run finish in the source application, then import it.";

/// A state with its own rule, because a reader should learn what the run is
/// doing rather than which event says so.
fn named(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "ChildWorkflowScheduled" | "ChildWorkflowAwaited" | "ChildRunStarted" | "ChildRunCompleted" | "ChildRunFailed"
        | "ChildRunCancelled" | "ChildRunTerminated" => ("open_run.child_workflow", "The open run has child workflows"),
        "ConditionWaitOpened" | "ConditionWaitSatisfied" | "ConditionWaitTimedOut" | "ConditionWaitCancelled" => {
            ("open_run.condition_wait", "The open run waits, or has waited, on a condition")
        }
        "SelectionResolved" | "SelectionOperationCancelled" | "SelectionCandidateReady" => {
            ("open_run.selection", "The open run uses select()")
        }
        "CooperativeCancellationDelivered" => {
            ("open_run.cancellation_delivered", "The open run is already cleaning up after a cancellation")
        }
        _ => return None,
    })
}

/// Refuses an open run that this Server hasn't been shown to continue, and
/// warns about one that needs a worker with a particular capability.
pub(super) fn check(bundle: &Php, compatibility: Option<&str>, errors: &mut Vec<Value>, warnings: &mut Vec<Value>) {
    let refuse = |errors: &mut Vec<Value>, rule: &str, what: &str| {
        if !errors.iter().any(|error| error["rule"] == rule) {
            errors.push(finding(rule, &format!("{what}, and this Server can't continue such a run. {REMEDY}")));
        }
    };
    let events = list(bundle.get("history_events"));
    let mut unproven: Vec<String> = Vec::new();
    for event in &events {
        let Some(kind) = text(event.get("type")) else { continue };
        if let Some((rule, what)) = named(kind) {
            refuse(errors, rule, what);
        } else if !EVENT_TYPES.contains(&kind) {
            let kind = format!("\"{kind}\"");
            if !unproven.contains(&kind) {
                unproven.push(kind);
            }
        }
        let field = |name: &str| event.at(&["payload", name]);
        if text(field("parallel_group_mode")) == Some("select") {
            refuse(errors, "open_run.selection", "The open run uses select()");
        } else if let Some(path) = field("parallel_group_path").filter(|path| !list(Some(path)).is_empty()) {
            if list(Some(path)).len() > 1 {
                refuse(errors, "open_run.nested_group", "The open run has a group inside another group");
            } else if !kind.starts_with("Activity") && !kind.starts_with("Timer") {
                refuse(errors, "open_run.group_member", "The open run has a group with members other than activities and timers");
            }
        }
        match kind {
            "WorkflowStarted" => {
                if text(field("parent_workflow_run_id")).is_some() {
                    refuse(errors, "open_run.child_of_parent", "The open run is a child workflow");
                }
                if ["execution_timeout_seconds", "run_timeout_seconds"].iter().any(|name| int(field(name)).is_some()) {
                    refuse(errors, "open_run.workflow_timeout", "The open run has an execution or run timeout");
                }
            }
            // Proven only for a signal that arrived before its timeout.
            "TimerCancelled" if text(field("timer_kind")) != Some("signal_timeout") => {
                refuse(errors, "open_run.timer_cancelled", "The open run has a cancelled timer");
            }
            "MessageCursorAdvanced" if !text(field("stream_key")).is_some_and(|key| key.starts_with("instance:")) => {
                refuse(errors, "open_run.message_stream", "The open run reads a message stream");
            }
            "CooperativeCancellationRequested" => warnings.push(finding("open_run.cancellation_requested",
                "The open run has a cancellation it hasn't seen yet. Only a worker that registers cooperative cancellation can continue it.")),
            _ => {}
        }
    }
    // An SDK worker doesn't read the embedded engine's signal timeout. It opens
    // a wait of its own when that timer fires, and so waits again from zero.
    if events.iter().any(|event| {
        text(event.get("type")) == Some("TimerScheduled") && text(event.at(&["payload", "timer_kind"])) == Some("signal_timeout")
            && !events.iter().any(|other| text(other.get("type")) == Some("SignalApplied")
                && text(other.at(&["payload", "signal_wait_id"])) == text(event.at(&["payload", "signal_wait_id"])))
    }) {
        refuse(errors, "open_run.signal_timeout", "The open run waits, or has waited in vain, for a signal with a timeout");
    }
    if !unproven.is_empty() {
        refuse(errors, "open_run.history_unproven", &format!("The open run's history holds {}", unproven.join(", ")));
    }
    let tasks = list(bundle.get("tasks"));
    if tasks.iter().any(|task| text(task.get("status")) == Some("failed")) {
        refuse(errors, "open_run.task_failed", "A task of the open run has failed");
    }
    for signal in list(bundle.get("signals")) {
        if text(signal.get("status")) == Some("received") {
            refuse(errors, "open_run.signal_not_consumed", "The open run has received a signal that its workflow hasn't consumed");
        }
    }
    for update in list(bundle.get("updates")) {
        if text(update.get("status")) == Some("accepted") {
            refuse(errors, "open_run.update_not_applied", "The open run has accepted an update that its workflow hasn't applied");
        }
    }
    if compatibility.is_some() {
        refuse(errors, "open_run.compatibility", "The open run is pinned to a worker compatibility marker");
    }
    // Something must be able to wake the run: a ready task, or a signal wait
    // that nothing has resolved. A run that waits on something refused above
    // already has its reason.
    let open_signal_wait = events.iter().any(|event| {
        let wait = text(event.at(&["payload", "signal_wait_id"]));
        text(event.get("type")) == Some("SignalWaitOpened") && !events.iter().any(|other| {
            matches!(text(other.get("type")), Some("SignalApplied"))
                && text(other.at(&["payload", "signal_wait_id"])) == wait
        })
    });
    let explained = errors.iter().any(|error| error["rule"].as_str().is_some_and(|rule| rule.starts_with("open_run.")));
    if !explained && !open_signal_wait && !tasks.iter().any(|task| text(task.get("status")) == Some("ready")) {
        refuse(errors, "open_run.nothing_pending", "The open run has no ready task and waits for no signal");
    }
}
