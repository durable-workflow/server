//! The one place that says which history events end a step or a run.
//!
//! Checks that ask "is this step finished?" each kept their own list of event
//! types. A list that missed one way to end refused a cancellation for as long
//! as its cleanup time lasted (Server #2077, #2084). Here every published
//! event type is a variant, and the match below has no default arm: a new
//! type doesn't compile until someone decides what it ends.

macro_rules! history_events {
    ($($name:ident),* $(,)?) => {
        /// Every published history event type.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum HistoryEvent { $($name),* }

        impl HistoryEvent {
            #[cfg(test)]
            pub(super) const ALL: &'static [HistoryEvent] = &[$(HistoryEvent::$name),*];

            pub(super) fn parse(event_type: &str) -> Option<Self> {
                match event_type {
                    $(stringify!($name) => Some(HistoryEvent::$name),)*
                    _ => None,
                }
            }

            #[cfg(test)]
            pub(super) fn name(self) -> &'static str {
                match self { $(HistoryEvent::$name => stringify!($name)),* }
            }
        }
    };
}

history_events! {
    StartAccepted, StartRejected, WorkflowStarted, WorkflowContinuedAsNew, ChildWorkflowScheduled, ChildRunStarted,
    ChildRunCompleted, ChildRunFailed, ChildRunCancelled, ChildRunTerminated, ConditionWaitOpened, ConditionWaitSatisfied,
    ConditionWaitTimedOut, SignalWaitOpened, SignalReceived, SignalApplied, UpdateAccepted, UpdateRejected, UpdateApplied,
    UpdateCompleted, RepairRequested, CancelRequested, WorkflowCancelled, TerminateRequested, WorkflowTerminated,
    ArchiveRequested, WorkflowArchived, ActivityScheduled, ActivityStarted, ActivityHeartbeatRecorded, ActivityRetryScheduled,
    ActivityCompleted, ActivityFailed, ActivityCancelled, ActivityTimedOut, FailureHandled, SideEffectRecorded,
    VersionMarkerRecorded, TimerScheduled, TimerFired, TimerCancelled, SearchAttributesUpserted, MemoUpserted,
    WorkflowTimedOut, WorkflowCompleted, WorkflowFailed, ParentClosePolicyApplied, ParentClosePolicyFailed,
    MessageCursorAdvanced, ScheduleCreated, SchedulePaused, ScheduleResumed, ScheduleUpdated, ScheduleTriggered,
    ScheduleDeleted, ScheduleTriggerSkipped, ChildWorkflowAwaited, ExternalSignalRequested, ExternalSignalDelivered,
    ExternalSignalFailed, ChildCancellationRequested, ChildCancellationResolved, ServiceCallStarted, ServiceCallCompleted,
    ServiceCallFailed, ServiceCallCancelled, ConditionWaitCancelled, SignalWaitCancelled, SignalRejected,
    CooperativeCancellationRequested, CooperativeCancellationDelivered, CancellationScopeOpened, ScopeCancellationRequested,
    CancellationScopeRequested, CancellationScopeDeliveryPrepared, CancellationScopeDelivered,
    CancellationScopeRequestConflicted, ActivityCancellationAcknowledged, SdkBehaviorFlagsActivated, SelectionCandidateReady,
    SelectionResolved, SelectionOperationCancelled, WorkflowTimeoutCleanupStarted, ParentCloseCancellationRequested,
    ActivityOutcomeRejected, ServiceOperationScheduled
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Activity,
    Timer,
    Condition,
    Signal,
    Child,
    ServiceCall,
    Selection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    Terminated,
}

/// What an event means for workflow replay (Server #2066).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReplayKind {
    /// A step the workflow authored; replay must match it against workflow code.
    Step,
    /// An outcome, input, or cancellation the workflow observes; replay must apply it.
    Outcome,
    /// Operational, audit, or schedule metadata; replay may safely ignore it.
    Information,
    /// Terminal event closing the run; nothing after it is for this workflow run.
    RunEnd,
}

impl ReplayKind {
    #[cfg(test)]
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Step => "step",
            Self::Outcome => "outcome",
            Self::Information => "information",
            Self::RunEnd => "run_end",
        }
    }
}

/// What an event ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    Ends(Step, End),
    /// The run is closed.
    Closes(End),
    /// The run is closed and another run carries the workflow on. For a parent
    /// its child is still open.
    Continues,
    Nothing,
}

impl HistoryEvent {
    pub(super) fn ending(self) -> Ending {
        use End::{Cancelled, Completed, Failed, Terminated, TimedOut};
        use Ending::{Closes, Continues, Ends, Nothing};
        use Step::{Activity, Child, Condition, Selection, ServiceCall, Signal, Timer};
        match self {
            HistoryEvent::ActivityCompleted => Ends(Activity, Completed),
            HistoryEvent::ActivityFailed => Ends(Activity, Failed),
            HistoryEvent::ActivityTimedOut => Ends(Activity, TimedOut),
            HistoryEvent::ActivityCancelled => Ends(Activity, Cancelled),
            HistoryEvent::TimerFired => Ends(Timer, Completed),
            HistoryEvent::TimerCancelled => Ends(Timer, Cancelled),
            HistoryEvent::ConditionWaitSatisfied => Ends(Condition, Completed),
            HistoryEvent::ConditionWaitTimedOut => Ends(Condition, TimedOut),
            HistoryEvent::ConditionWaitCancelled => Ends(Condition, Cancelled),
            HistoryEvent::SignalApplied => Ends(Signal, Completed),
            HistoryEvent::SignalWaitCancelled => Ends(Signal, Cancelled),
            HistoryEvent::ChildRunCompleted => Ends(Child, Completed),
            HistoryEvent::ChildRunFailed => Ends(Child, Failed),
            HistoryEvent::ChildRunCancelled => Ends(Child, Cancelled),
            HistoryEvent::ChildRunTerminated => Ends(Child, Terminated),
            HistoryEvent::ServiceCallCompleted => Ends(ServiceCall, Completed),
            HistoryEvent::ServiceCallFailed => Ends(ServiceCall, Failed),
            HistoryEvent::ServiceCallCancelled => Ends(ServiceCall, Cancelled),
            HistoryEvent::SelectionResolved => Ends(Selection, Completed),
            HistoryEvent::SelectionOperationCancelled => Ends(Selection, Cancelled),
            HistoryEvent::WorkflowCompleted => Closes(Completed),
            HistoryEvent::WorkflowFailed => Closes(Failed),
            HistoryEvent::WorkflowTimedOut => Closes(TimedOut),
            HistoryEvent::WorkflowCancelled => Closes(Cancelled),
            HistoryEvent::WorkflowTerminated => Closes(Terminated),
            HistoryEvent::WorkflowContinuedAsNew => Continues,
            HistoryEvent::StartAccepted | HistoryEvent::StartRejected | HistoryEvent::WorkflowStarted |
            HistoryEvent::ChildWorkflowScheduled | HistoryEvent::ChildRunStarted | HistoryEvent::ConditionWaitOpened |
            HistoryEvent::SignalWaitOpened | HistoryEvent::SignalReceived | HistoryEvent::UpdateAccepted |
            HistoryEvent::UpdateRejected | HistoryEvent::UpdateApplied | HistoryEvent::UpdateCompleted |
            HistoryEvent::RepairRequested | HistoryEvent::CancelRequested | HistoryEvent::TerminateRequested |
            HistoryEvent::ArchiveRequested | HistoryEvent::WorkflowArchived | HistoryEvent::ActivityScheduled |
            HistoryEvent::ActivityStarted | HistoryEvent::ActivityHeartbeatRecorded | HistoryEvent::ActivityRetryScheduled |
            HistoryEvent::FailureHandled | HistoryEvent::SideEffectRecorded | HistoryEvent::VersionMarkerRecorded |
            HistoryEvent::TimerScheduled | HistoryEvent::SearchAttributesUpserted | HistoryEvent::MemoUpserted |
            HistoryEvent::ParentClosePolicyApplied | HistoryEvent::ParentClosePolicyFailed |
            HistoryEvent::MessageCursorAdvanced | HistoryEvent::ScheduleCreated | HistoryEvent::SchedulePaused |
            HistoryEvent::ScheduleResumed | HistoryEvent::ScheduleUpdated | HistoryEvent::ScheduleTriggered |
            HistoryEvent::ScheduleDeleted | HistoryEvent::ScheduleTriggerSkipped | HistoryEvent::ChildWorkflowAwaited |
            HistoryEvent::ExternalSignalRequested | HistoryEvent::ExternalSignalDelivered |
            HistoryEvent::ExternalSignalFailed | HistoryEvent::ChildCancellationRequested |
            HistoryEvent::ChildCancellationResolved | HistoryEvent::ServiceCallStarted | HistoryEvent::SignalRejected |
            HistoryEvent::CooperativeCancellationRequested | HistoryEvent::CooperativeCancellationDelivered |
            HistoryEvent::CancellationScopeOpened | HistoryEvent::ScopeCancellationRequested |
            HistoryEvent::CancellationScopeRequested | HistoryEvent::CancellationScopeDeliveryPrepared |
            HistoryEvent::CancellationScopeDelivered | HistoryEvent::CancellationScopeRequestConflicted |
            HistoryEvent::ActivityCancellationAcknowledged | HistoryEvent::SdkBehaviorFlagsActivated |
            HistoryEvent::SelectionCandidateReady | HistoryEvent::WorkflowTimeoutCleanupStarted |
            HistoryEvent::ParentCloseCancellationRequested | HistoryEvent::ActivityOutcomeRejected |
            HistoryEvent::ServiceOperationScheduled => Nothing,
        }
    }

    /// How workflow replay treats this event type (Server #2066).
    /// No default arm: a new event type does not compile until its replay kind
    /// is declared here and in `history-event-payloads.schema.json`.
    #[cfg(test)]
    pub(super) fn replay_kind(self) -> ReplayKind {
        use ReplayKind::{Information, Outcome, RunEnd, Step};
        match self {
            HistoryEvent::ActivityScheduled
            | HistoryEvent::TimerScheduled
            | HistoryEvent::ChildWorkflowScheduled
            | HistoryEvent::ChildWorkflowAwaited
            | HistoryEvent::ConditionWaitOpened
            | HistoryEvent::SignalWaitOpened
            | HistoryEvent::SideEffectRecorded
            | HistoryEvent::VersionMarkerRecorded
            | HistoryEvent::SearchAttributesUpserted
            | HistoryEvent::MemoUpserted
            | HistoryEvent::ExternalSignalRequested
            | HistoryEvent::ServiceOperationScheduled
            | HistoryEvent::ServiceCallStarted
            | HistoryEvent::CancellationScopeOpened
            | HistoryEvent::ScopeCancellationRequested
            | HistoryEvent::CooperativeCancellationDelivered
            | HistoryEvent::CancellationScopeDeliveryPrepared
            | HistoryEvent::SelectionOperationCancelled
            | HistoryEvent::SdkBehaviorFlagsActivated
            | HistoryEvent::FailureHandled
            | HistoryEvent::UpdateCompleted => Step,

            HistoryEvent::WorkflowStarted
            | HistoryEvent::ActivityStarted
            | HistoryEvent::ActivityRetryScheduled
            | HistoryEvent::ActivityCompleted
            | HistoryEvent::ActivityFailed
            | HistoryEvent::ActivityCancelled
            | HistoryEvent::ActivityTimedOut
            | HistoryEvent::ActivityCancellationAcknowledged
            | HistoryEvent::TimerFired
            | HistoryEvent::TimerCancelled
            | HistoryEvent::ConditionWaitSatisfied
            | HistoryEvent::ConditionWaitTimedOut
            | HistoryEvent::ConditionWaitCancelled
            | HistoryEvent::SignalReceived
            | HistoryEvent::SignalApplied
            | HistoryEvent::SignalRejected
            | HistoryEvent::SignalWaitCancelled
            | HistoryEvent::UpdateAccepted
            | HistoryEvent::UpdateApplied
            | HistoryEvent::MessageCursorAdvanced
            | HistoryEvent::ChildRunStarted
            | HistoryEvent::ChildRunCompleted
            | HistoryEvent::ChildRunFailed
            | HistoryEvent::ChildRunCancelled
            | HistoryEvent::ChildRunTerminated
            | HistoryEvent::ChildCancellationRequested
            | HistoryEvent::ChildCancellationResolved
            | HistoryEvent::ExternalSignalDelivered
            | HistoryEvent::ExternalSignalFailed
            | HistoryEvent::ServiceCallCompleted
            | HistoryEvent::ServiceCallFailed
            | HistoryEvent::ServiceCallCancelled
            | HistoryEvent::SelectionCandidateReady
            | HistoryEvent::SelectionResolved
            | HistoryEvent::CooperativeCancellationRequested
            | HistoryEvent::CancellationScopeRequested
            | HistoryEvent::CancellationScopeDelivered
            | HistoryEvent::CancellationScopeRequestConflicted => Outcome,

            HistoryEvent::WorkflowCompleted
            | HistoryEvent::WorkflowFailed
            | HistoryEvent::WorkflowTimedOut
            | HistoryEvent::WorkflowCancelled
            | HistoryEvent::WorkflowTerminated
            | HistoryEvent::WorkflowContinuedAsNew => RunEnd,

            HistoryEvent::StartAccepted
            | HistoryEvent::StartRejected
            | HistoryEvent::RepairRequested
            | HistoryEvent::CancelRequested
            | HistoryEvent::TerminateRequested
            | HistoryEvent::ArchiveRequested
            | HistoryEvent::WorkflowArchived
            | HistoryEvent::ActivityHeartbeatRecorded
            | HistoryEvent::ActivityOutcomeRejected
            | HistoryEvent::UpdateRejected
            | HistoryEvent::ParentClosePolicyApplied
            | HistoryEvent::ParentClosePolicyFailed
            | HistoryEvent::ParentCloseCancellationRequested
            | HistoryEvent::WorkflowTimeoutCleanupStarted
            | HistoryEvent::ScheduleCreated
            | HistoryEvent::SchedulePaused
            | HistoryEvent::ScheduleResumed
            | HistoryEvent::ScheduleUpdated
            | HistoryEvent::ScheduleTriggered
            | HistoryEvent::ScheduleDeleted
            | HistoryEvent::ScheduleTriggerSkipped => Information,
        }
    }
}

/// What an event of this type ends.
pub(super) fn ending(event_type: &str) -> Ending {
    HistoryEvent::parse(event_type).map_or(Ending::Nothing, HistoryEvent::ending)
}

/// Whether an event ends an activity on its own. A cancelled one is ended by
/// a request, which may still wait for the activity to stop.
pub(super) fn ends_activity_itself(event_type: &str) -> bool {
    match ending(event_type) {
        Ending::Ends(Step::Activity, end) => match end {
            End::Completed | End::Failed | End::TimedOut | End::Terminated => true,
            End::Cancelled => false,
        },
        _ => false,
    }
}

/// `CooperativeCancellationDelivery::RESOLUTION_TYPES`: whether an event is
/// the outcome of the call at its sequence. A wait that was itself cancelled
/// isn't one: the cancellation that ended it is delivered there.
pub(super) fn resolves_call(event_type: &str) -> bool {
    match ending(event_type) {
        Ending::Ends(Step::Condition | Step::Signal, End::Cancelled) => false,
        Ending::Ends(..) => true,
        Ending::Closes(_) | Ending::Continues | Ending::Nothing => false,
    }
}

/// `serviceCallStartedEventIsVisible` on a recorded admission event. A
/// scheduled event names its own visibility, since its `wait_for` is the
/// scheduler's.
pub(super) fn resumed_at_admission(payload: &serde_json::Value) -> bool {
    if let Some(visible) = payload["workflow_resume_on_admission"].as_bool() {
        return visible;
    }
    payload["wait_for"] == "accepted" || payload["operation_mode"] == "async" || payload["service_call"]["wait_for"] == "accepted"
}

/// The recorded failure policy field of a group frame: whether the group ends
/// with its first failed member.
pub(super) const GROUP_POLICY: &str = "parallel_group_policy";

/// The event that closed a run, in SQL. `WorkflowContinuedAsNew` isn't one: a
/// parent's child goes on in the next run.
pub(super) const RUN_CLOSURE_SQL: &str = "SELECT id,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('WorkflowCompleted','WorkflowFailed','WorkflowTimedOut','WorkflowCancelled','WorkflowTerminated') ORDER BY sequence LIMIT 1";

/// How a parent records a child's closure: the child's status and the event
/// type it stands for. A child that timed out failed, as its `ChildRunFailed`
/// says, and released SDKs compare the two.
pub(super) fn child_closure(event_type: &str) -> Option<(&'static str, &'static str)> {
    let Ending::Closes(end) = ending(event_type) else {
        return None;
    };
    Some(match end {
        End::Completed => ("completed", "WorkflowCompleted"),
        End::Failed | End::TimedOut => ("failed", "WorkflowFailed"),
        End::Cancelled => ("cancelled", "WorkflowCancelled"),
        End::Terminated => ("terminated", "WorkflowTerminated"),
    })
}

/// The wait resolutions other writers recorded after a claim's history cut.
/// The event types are `CooperativeCancellationDelivery::RESOLUTION_TYPES`.
pub(super) const RESOLUTION_AFTER_CUT_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND (workflow_task_id IS NULL OR workflow_task_id<>$3) AND event_type IN ('ActivityCompleted','ActivityFailed','ActivityCancelled','ActivityTimedOut','TimerFired','TimerCancelled','ConditionWaitSatisfied','ConditionWaitTimedOut','SignalApplied','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','SelectionResolved','SelectionOperationCancelled') ORDER BY sequence";

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn names(accepted: impl Fn(HistoryEvent) -> bool) -> BTreeSet<&'static str> {
        HistoryEvent::ALL.iter().filter(|event| accepted(**event)).map(|event| event.name()).collect()
    }

    /// The event types a statement names in quotes.
    fn listed(sql: &str) -> BTreeSet<&str> {
        sql.split('\'').skip(1).step_by(2).filter(|name| HistoryEvent::parse(name).is_some()).collect()
    }

    #[test]
    fn every_published_event_type_is_classified() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../resources/platform-protocol-specs/history-event-payloads.schema.json")).unwrap();
        let published: BTreeSet<_> =
            schema["$defs"]["historyEventType"]["enum"].as_array().unwrap().iter().map(|name| name.as_str().unwrap()).collect();
        assert_eq!(names(|_| true), published);
        for event in HistoryEvent::ALL {
            assert_eq!(HistoryEvent::parse(event.name()), Some(*event));
        }

        // Server #2066: every published history event type declares its replay kind,
        // and every payload schema under $defs.payloads carries the matching kind.
        let kinds = schema["$defs"]["historyEventType"]["x-durable-workflow-replay-kinds"]
            .as_object()
            .expect("x-durable-workflow-replay-kinds map must be present");
        let declared_names: BTreeSet<&str> = kinds.keys().map(String::as_str).collect();
        assert_eq!(declared_names, published, "every published event type must declare a replay kind");
        for event in HistoryEvent::ALL {
            assert_eq!(
                kinds[event.name()].as_str(),
                Some(event.replay_kind().as_str()),
                "replay kind mismatch for {}",
                event.name()
            );
        }
        let payloads = schema["$defs"]["payloads"].as_object().unwrap();
        for (event_name, definition) in payloads {
            let event = HistoryEvent::parse(event_name)
                .unwrap_or_else(|| panic!("unknown event in $defs.payloads: {event_name}"));
            assert_eq!(
                definition["x-durable-workflow-replay-kind"].as_str(),
                Some(event.replay_kind().as_str()),
                "$defs.payloads.{event_name} must declare matching x-durable-workflow-replay-kind"
            );
        }
        let rules = schema["$defs"]["historyEventType"]["x-durable-workflow-replay-kind-rules"]
            .as_object()
            .expect("x-durable-workflow-replay-kind-rules must be present");
        for kind in ["step", "outcome", "information", "run_end"] {
            assert!(rules["kinds"].get(kind).is_some(), "missing rule for replay kind {kind}");
        }
        assert!(
            rules["non_ignorable_payload_keys"].as_array().is_some_and(|keys| !keys.is_empty()),
            "x-durable-workflow-replay-kind-rules.non_ignorable_payload_keys must be non-empty"
        );
    }

    #[test]
    fn statements_name_every_way_to_end() {
        assert_eq!(listed(RUN_CLOSURE_SQL), names(|event| matches!(event.ending(), Ending::Closes(_))));
        assert_eq!(listed(RESOLUTION_AFTER_CUT_SQL), names(|event| resolves_call(event.name())));
    }
}
