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
    }

    #[test]
    fn statements_name_every_way_to_end() {
        assert_eq!(listed(RUN_CLOSURE_SQL), names(|event| matches!(event.ending(), Ending::Closes(_))));
        assert_eq!(listed(RESOLUTION_AFTER_CUT_SQL), names(|event| resolves_call(event.name())));
        // A lost wake follows an outcome the Server recorded by itself. A
        // cancellation is recorded by the turn that delivers it, and a signal
        // and a wait's timeout wake the run with a task of their own.
        let own = names(|event| match event.ending() {
            Ending::Ends(Step::Activity, end) => end != End::Cancelled,
            Ending::Ends(Step::Timer | Step::Condition | Step::Selection, end) => end == End::Completed,
            Ending::Ends(Step::Child, _) => true,
            _ => event == HistoryEvent::UpdateApplied,
        });
        assert_eq!(listed(crate::runtime::lost_wakes::OUTCOMES), own);
        let latest = own.into_iter().chain(["ActivityCancellationAcknowledged"]).collect();
        assert_eq!(listed(crate::runtime::lost_wakes::LATEST_OUTCOME), latest);
    }
}
