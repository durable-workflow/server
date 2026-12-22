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
    "CooperativeCancellationRequested", "ChildWorkflowScheduled", "ChildRunStarted", "ChildRunCompleted", "ChildRunFailed",
    "ConditionWaitOpened", "ConditionWaitSatisfied", "ConditionWaitTimedOut",
];

/// What to do with a run this Server doesn't accept.
const REMEDY: &str = "Let the run finish in the source application, then import it.";

/// Where a worker turns cooperative cancellation on.
const COOPERATIVE: &str = "To turn it on: PHP, new Worker(enableCooperativeCancellation: true); Python, Worker(capabilities=[\"cooperative_cancellation\"]); Rust, Worker::cooperative_cancellation(true). Go and TypeScript workers always have it. The Laravel and Symfony workers of PHP SDK 3.63.3 and earlier have no setting for it.";

/// A state with its own rule, because a reader should learn what the run is
/// doing rather than which event says so.
fn named(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "ChildRunCancelled" | "ChildRunTerminated" => {
            ("open_run.child_workflow", "The open run has a child workflow that was cancelled or terminated")
        }
        "ConditionWaitCancelled" => ("open_run.condition_wait", "The open run has a condition wait that was cancelled"),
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
            } else if !["Activity", "Timer", "Child"].iter().any(|member| kind.starts_with(member)) {
                refuse(errors, "open_run.group_member", "The open run has a group with members other than activities, timers and child workflows");
            }
        }
        match kind {
            "WorkflowStarted" => {
                if let Some(parent) = text(field("parent_workflow_run_id")) {
                    if text(field("continued_from_run_id")).or_else(|| text(field("retry_of_child_workflow_run_id"))).is_some() {
                        refuse(errors, "open_run.child_continued", "The open run is a child workflow that continued as new or was retried");
                    } else {
                        let workflow = text(field("parent_workflow_instance_id")).unwrap_or_default();
                        warnings.push(finding("open_run.child_of_parent",
                            &format!("The open run is a child of workflow [{workflow}]. Import the parent's run [{parent}] too, after this one. Until then the parent doesn't get this run's result.")));
                    }
                }
                if ["execution_timeout_seconds", "run_timeout_seconds"].iter().any(|name| int(field(name)).is_some()) {
                    refuse(errors, "open_run.workflow_timeout", "The open run has an execution or run timeout");
                }
            }
            "ChildRunStarted" if int(field("child_run_number")).is_some_and(|number| number > 1) => {
                refuse(errors, "open_run.child_continued", "The open run has a child workflow that continued as new or was retried");
            }
            "ChildWorkflowScheduled" if text(field("parent_close_policy")) == Some("request_cancellation")
                || text(field("cancellation_policy")).is_some_and(|policy| policy != "abandon") => {
                let rule = "open_run.child_cancellation_policy";
                if !warnings.iter().any(|warning| warning["rule"] == rule) {
                    warnings.push(finding(rule, &format!("The open run starts a child workflow with a cancellation policy. Use a worker with cooperative cancellation. Any other worker can't start another child with such a policy, and the run waits until one that can takes it over. {COOPERATIVE}")));
                }
            }
            // Proven only for a wait that ended before its timeout.
            "TimerCancelled" if !matches!(text(field("timer_kind")), Some("signal_timeout" | "condition_timeout")) => {
                refuse(errors, "open_run.timer_cancelled", "The open run has a cancelled timer");
            }
            "MessageCursorAdvanced" if !text(field("stream_key")).is_some_and(|key| key.starts_with("instance:")) => {
                refuse(errors, "open_run.message_stream", "The open run reads a message stream");
            }
            "CooperativeCancellationRequested" => warnings.push(finding("open_run.cancellation_requested",
                &format!("The open run has a cancellation it hasn't seen yet. Only a worker with cooperative cancellation can continue it. {COOPERATIVE}"))),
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
    if super::workflow_import_conditions::repeated(bundle) {
        refuse(errors, "open_run.condition_repeated", "The open run has two condition waits in a row that a worker can't tell apart");
    }
    if !unproven.is_empty() {
        refuse(errors, "open_run.history_unproven", &format!("The open run's history holds {}", unproven.join(", ")));
    }
    let tasks = list(bundle.get("tasks"));
    if tasks.iter().any(|task| text(task.get("status")) == Some("failed")) {
        refuse(errors, "open_run.task_failed", "A task of the open run has failed");
    }
    for update in list(bundle.get("updates")) {
        if text(update.get("status")) == Some("accepted") {
            refuse(errors, "open_run.update_not_applied", "The open run has accepted an update that its workflow hasn't applied");
        }
    }
    if compatibility.is_some() {
        refuse(errors, "open_run.compatibility", "The open run is pinned to a worker compatibility marker");
    }
    // Something must be able to wake the run: a ready task, a signal or
    // condition wait that nothing has resolved, or an open child. A run that
    // waits on something refused above already has its reason.
    let open_wait = events.iter().any(|event| {
        let (id, ends): (_, &[&str]) = match text(event.get("type")) {
            Some("SignalWaitOpened") => ("signal_wait_id", &["SignalApplied"]),
            Some("ConditionWaitOpened") => ("condition_wait_id", &["ConditionWaitSatisfied", "ConditionWaitTimedOut"]),
            _ => return false,
        };
        !events.iter().any(|other| {
            text(other.get("type")).is_some_and(|kind| ends.contains(&kind))
                && text(other.at(&["payload", id])) == text(event.at(&["payload", id]))
        })
    });
    let explained = errors.iter().any(|error| error["rule"].as_str().is_some_and(|rule| rule.starts_with("open_run.")));
    if !explained && !open_wait && super::workflow_import_children::open_children(bundle).is_empty()
        && !tasks.iter().any(|task| text(task.get("status")) == Some("ready")) {
        refuse(errors, "open_run.nothing_pending", "The open run has no ready task and waits for no signal, condition or child workflow");
    }
}
