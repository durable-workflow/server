use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use durable_workflow_server::{
    codec::{Value as Payload, ValueCodec},
    runtime::Runtime,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use sqlx::{
    ConnectOptions, MySql, Postgres, migrate::MigrateDatabase, mysql::MySqlConnectOptions,
    postgres::PgConnectOptions,
};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
};

#[path = "execution/yaml_subset.rs"]
mod yaml_subset;
#[path = "execution/published_schemas.rs"]
mod published_schemas;
/// A whole run of this binary reaches every route an allowance names.
const AUDIT_SCHEMA_ALLOWANCES: bool = true;

#[path = "execution/one_cancel.rs"]
mod one_cancel;
#[path = "execution/event_times.rs"]
mod event_times;
#[cfg(debug_assertions)]
#[path = "execution/two_clocks.rs"]
mod two_clocks;
#[path = "execution/late_cancellations.rs"]
mod late_cancellations;
#[path = "execution/long_histories.rs"]
mod long_histories;
#[path = "execution/schedules.rs"]
mod schedules;

#[path = "execution/visibility.rs"]
mod visibility;
#[path = "execution/background_rows.rs"]
mod background_rows;
#[path = "execution/bounded_lists.rs"]
mod bounded_lists;
#[path = "execution/visibility_collation.rs"]
mod visibility_collation;

#[path = "execution/version_usage.rs"]
mod version_usage;

#[path = "execution/retirement.rs"]
mod retirement;

#[path = "execution/memos.rs"]
mod memos;

#[path = "execution/continuations.rs"]
mod continuations;

#[path = "execution/admission.rs"]
mod admission;

#[path = "execution/role_tokens.rs"]
mod role_tokens;
#[path = "execution/auth_hardening.rs"]
mod auth_hardening;
#[path = "execution/viewer_role.rs"]
mod viewer_role;
#[path = "execution/waterline_sessions.rs"]
mod waterline_sessions;
#[path = "execution/waterline_ui.rs"]
mod waterline_ui;
#[path = "execution/operator_metrics.rs"]
mod operator_metrics;

#[path = "execution/namespaces.rs"]
mod namespaces;

#[path = "execution/late_workflow_claims.rs"]
mod late_workflow_claims;
#[path = "execution/not_recorded_receipts.rs"]
mod not_recorded_receipts;
#[path = "execution/search_attributes.rs"]
mod search_attributes;
#[path = "execution/search_attribute_upserts.rs"]
mod search_attribute_upserts;

#[path = "execution/storage_test.rs"]
mod storage_test;

#[path = "execution/default_retries.rs"]
mod default_retries;
#[path = "execution/named_timers.rs"]
mod named_timers;

#[path = "execution/named_signal_timeouts.rs"]
mod named_signal_timeouts;

#[path = "execution/command_context.rs"]
mod command_context;
#[path = "execution/signal_claims.rs"]
mod signal_claims;
#[path = "execution/arrivals.rs"]
mod arrivals;
#[path = "execution/awaited_cancellation.rs"]
mod awaited_cancellation;
#[path = "execution/cancellation_points.rs"]
mod cancellation_points;
#[path = "execution/parallel_cancellation.rs"]
mod parallel_cancellation;
#[path = "execution/unscheduled_group_cancellation.rs"]
mod unscheduled_group_cancellation;
#[path = "execution/delivered_condition_waits.rs"]
mod delivered_condition_waits;
#[path = "execution/scoped_child_cancellations.rs"]
mod scoped_child_cancellations;
#[path = "execution/cleanup_steps.rs"]
mod cleanup_steps;
#[path = "execution/steps_before_cancellation.rs"]
mod steps_before_cancellation;
#[path = "execution/parallel_group_policies.rs"]
mod parallel_group_policies;
#[path = "execution/parallel_group_replay_tasks.rs"]
mod parallel_group_replay_tasks;
#[path = "execution/runtime_credentials.rs"]
mod runtime_credentials;
#[path = "execution/lease_credentials.rs"]
mod lease_credentials;
#[path = "execution/formal_leases.rs"]
mod formal_leases;
#[path = "execution/formal_lease_extended.rs"]
mod formal_lease_extended;
#[path = "execution/foreign_tasks.rs"]
mod foreign_tasks;
#[path = "execution/formal_history.rs"]
mod formal_history;
#[path = "execution/formal_receipts.rs"]
mod formal_receipts;
#[path = "execution/formal_versioning.rs"]
mod formal_versioning;
#[path = "execution/property_models.rs"]
mod property_models;
#[path = "execution/concurrent_races.rs"]
mod concurrent_races;
#[path = "execution/route_policy.rs"]
mod route_policy;
#[path = "execution/selected_run_signals.rs"]
mod selected_run_signals;

#[path = "execution/worker_incarnations.rs"]
mod worker_incarnations;

#[path = "execution/command_keys.rs"]
mod command_keys;
#[path = "execution/timeout_cleanup.rs"]
mod timeout_cleanup;
#[path = "execution/grouped_condition_waits.rs"]
mod grouped_condition_waits;
#[path = "execution/hand_out_failures.rs"]
mod hand_out_failures;
#[path = "execution/held_activities.rs"]
mod held_activities;
#[path = "execution/storage_admission.rs"]
mod storage_admission;
#[path = "execution/worker_contracts.rs"]
mod worker_contracts;

#[path = "execution/worker_deregistration.rs"]
mod worker_deregistration;

#[path = "execution/worker_listing.rs"]
mod worker_listing;
#[path = "execution/activity_failure_fields.rs"]
mod activity_failure_fields;
#[path = "execution/activity_failure_causes.rs"]
mod activity_failure_causes;
#[path = "execution/query_worker_results.rs"]
mod query_worker_results;
#[path = "execution/refused_commands.rs"]
mod refused_commands;
#[path = "execution/rejected_updates.rs"]
mod rejected_updates;
#[path = "execution/heartbeat_resume.rs"]
mod heartbeat_resume;
#[path = "execution/sticky_execution.rs"]
mod sticky_execution;
#[path = "execution/early_update_contracts.rs"]
mod early_update_contracts;
#[path = "execution/task_queue_pauses.rs"]
mod task_queue_pauses;
#[path = "execution/continue_messages.rs"]
mod continue_messages;
#[path = "execution/update_wait.rs"]
mod update_wait;
#[path = "execution/update_validation.rs"]
mod update_validation;
#[path = "execution/keyless_condition_waits.rs"]
mod keyless_condition_waits;
#[path = "execution/payload_limits.rs"]
mod payload_limits;
#[path = "execution/stopping.rs"]
mod stopping;
#[path = "execution/protected_payloads.rs"]
mod protected_payloads;
#[path = "execution/start_definition.rs"]
mod start_definition;
#[path = "execution/payload_discovery.rs"]
mod payload_discovery;
#[path = "execution/signal_rejection.rs"]
mod signal_rejection;
#[path = "execution/unfit_signals.rs"]
mod unfit_signals;
#[path = "execution/cooperative_waits.rs"]
mod cooperative_waits;
#[path = "execution/cooperative_local_cleanup.rs"]
mod cooperative_local_cleanup;
#[path = "execution/stale_claim_refusal_order.rs"]
mod stale_claim_refusal_order;
#[cfg(debug_assertions)]
#[path = "execution/cancellation_turn_repair.rs"]
mod cancellation_turn_repair;
#[path = "execution/given_up_claims.rs"]
mod given_up_claims;
#[path = "execution/checkpointed_steps.rs"]
mod checkpointed_steps;
#[path = "execution/scope_checkpoints.rs"]
mod scope_checkpoints;
#[path = "execution/checkpoint_waits.rs"]
mod checkpoint_waits;
#[path = "execution/prepared_local_activities.rs"]
mod prepared_local_activities;
#[path = "execution/pauses.rs"]
mod pauses;
#[path = "execution/prepared_local_groups.rs"]
mod prepared_local_groups;
#[path = "execution/late_scope_deliveries.rs"]
mod late_scope_deliveries;
#[path = "execution/scope_execution.rs"]
mod scope_execution;
#[path = "execution/scope_exit.rs"]
mod scope_exit;
#[path = "execution/ended_steps.rs"]
mod ended_steps;
#[path = "execution/scoped_task_history.rs"]
mod scoped_task_history;
#[path = "execution/scope_cleanup.rs"]
mod scope_cleanup;
#[path = "execution/scope_local_members.rs"]
mod scope_local_members;
#[path = "execution/group_cancellation.rs"]
mod group_cancellation;
#[path = "execution/scope_groups.rs"]
mod scope_groups;
#[path = "execution/scope_waits.rs"]
mod scope_waits;
#[path = "execution/scope_outer_steps.rs"]
mod scope_outer_steps;
#[path = "execution/sdk_behavior_flags.rs"]
mod sdk_behavior_flags;
#[path = "execution/child_policies.rs"]
mod child_policies;
#[path = "execution/definition_routing.rs"]
mod definition_routing;
#[path = "execution/worker_admission.rs"]
mod worker_admission;
#[path = "execution/worker_slot_diagnostics.rs"]
mod worker_slot_diagnostics;
#[path = "execution/local_activities.rs"]
mod local_activities;
#[path = "execution/completion_budget.rs"]
mod completion_budget;
/// `WorkflowDefinitionRouting::ENTRY_VALIDATION_CAPABILITY`.
const ENTRY_VALIDATION: &str = "workflow_entry_arguments_validation";
#[path = "execution/parent_close_policies.rs"]
mod parent_close_policies;
#[path = "execution/history_pages.rs"]
mod history_pages;
#[path = "execution/history_waits.rs"]
mod history_waits;
#[path = "execution/declared_signals.rs"]
mod declared_signals;
#[path = "execution/worker_history_presentation.rs"]
mod worker_history_presentation;
#[path = "execution/message_streams.rs"]
mod message_streams;
#[path = "execution/poll_waits.rs"]
mod poll_waits;
#[path = "execution/poll_capacity.rs"]
mod poll_capacity;
#[path = "execution/child_cascade.rs"]
mod child_cascade;
#[path = "execution/completion_open_work.rs"]
mod completion_open_work;
#[path = "execution/query_open_tasks.rs"]
mod query_open_tasks;
#[path = "execution/replay_history.rs"]
mod replay_history;
#[path = "execution/retry_message_tasks.rs"]
mod retry_message_tasks;
#[path = "execution/update_admission.rs"]
mod update_admission;
#[path = "execution/cancellation_beside_messages.rs"]
mod cancellation_beside_messages;
#[path = "execution/wait_endings.rs"]
mod wait_endings;
#[path = "execution/updates_beside_wakes.rs"]
mod updates_beside_wakes;
#[path = "execution/update_wake_order.rs"]
mod update_wake_order;

#[path = "execution/worker_pressure.rs"]
mod worker_pressure;

#[path = "execution/version_markers.rs"]
mod version_markers;

#[path = "execution/activity_lease_renewal.rs"]
mod activity_lease_renewal;

#[path = "execution/system_metrics.rs"]
mod system_metrics;

#[path = "execution/prometheus_metrics.rs"]
mod prometheus_metrics;

#[path = "execution/activity_deadlines.rs"]
mod activity_deadlines;
#[path = "execution/avro_json_activity_poll.rs"]
mod avro_json_activity_poll;
#[path = "execution/avro_json_signal_input.rs"]
mod avro_json_signal_input;
#[path = "execution/avro_json_selected_run_signal_input.rs"]
mod avro_json_selected_run_signal_input;
#[path = "execution/avro_json_signal_with_start_input.rs"]
mod avro_json_signal_with_start_input;
#[path = "execution/avro_json_update_input.rs"]
mod avro_json_update_input;
#[path = "execution/avro_json_message_stream_input.rs"]
mod avro_json_message_stream_input;
#[path = "execution/avro_json_activity_worker_input.rs"]
mod avro_json_activity_worker_input;
#[path = "execution/avro_json_workflow_worker_input.rs"]
mod avro_json_workflow_worker_input;
#[path = "execution/avro_json_workflow_task_responses.rs"]
mod avro_json_workflow_task_responses;
#[path = "execution/avro_json_strict_workflow_workers.rs"]
mod avro_json_strict_workflow_workers;
#[path = "execution/avro_json_strict_activity_workers.rs"]
mod avro_json_strict_activity_workers;
#[path = "execution/strict_cleanup_activities.rs"]
mod strict_cleanup_activities;
#[path = "execution/reserved_before_cancellation.rs"]
mod reserved_before_cancellation;

#[path = "execution/lock_free_waiting.rs"]
mod lock_free_waiting;
#[path = "execution/read_snapshots.rs"]
mod read_snapshots;
#[path = "execution/query_responses.rs"]
mod query_responses;
#[path = "execution/query_closed_runs.rs"]
mod query_closed_runs;
#[path = "execution/history_export.rs"]
mod history_export;
#[path = "execution/input_envelopes.rs"]
mod input_envelopes;
#[path = "execution/values_come_back.rs"]
mod values_come_back;
#[path = "execution/workflow_repair.rs"]
mod workflow_repair;
#[path = "execution/history_retention.rs"]
mod history_retention;
#[path = "execution/restarted_polls.rs"]
mod restarted_polls;
#[path = "execution/retention_plan.rs"]
mod retention_plan;
#[path = "execution/repair_status.rs"]
mod repair_status;
#[path = "execution/repair_pass.rs"]
mod repair_pass;
#[path = "execution/activity_lease_expiry.rs"]
mod activity_lease_expiry;
#[path = "execution/worker_replacement.rs"]
mod worker_replacement;
#[path = "execution/structural_limits.rs"]
mod structural_limits;
#[path = "execution/concurrent_waits.rs"]
mod concurrent_waits;
#[path = "execution/standalone_activities.rs"]
mod standalone_activities;
#[path = "execution/archive.rs"]
mod archive;
#[path = "execution/redrive.rs"]
mod redrive;
#[path = "execution/redrive_records.rs"]
mod redrive_records;
#[path = "execution/build_pins.rs"]
mod build_pins;
#[path = "execution/deployments.rs"]
mod deployments;
#[path = "execution/priority_fairness.rs"]
mod priority_fairness;
#[path = "execution/completion_rules.rs"]
mod completion_rules;
#[path = "execution/command_batches.rs"]
mod command_batches;
#[path = "execution/child_open_parent_task.rs"]
mod child_open_parent_task;
#[path = "execution/update_routing.rs"]
mod update_routing;
#[path = "execution/update_delivery_diagnostics.rs"]
mod update_delivery_diagnostics;
#[path = "execution/json_doubles.rs"]
mod json_doubles;
#[path = "execution/update_reads.rs"]
mod update_reads;
#[path = "execution/replay_clock.rs"]
mod replay_clock;
#[path = "execution/command_payloads.rs"]
mod command_payloads;
#[path = "execution/activity_timeout_pass.rs"]
mod activity_timeout_pass;
#[path = "execution/start_request.rs"]
mod start_request;
#[path = "execution/command_requests.rs"]
mod command_requests;
#[path = "execution/bridge_adapters.rs"]
mod bridge_adapters;
#[path = "execution/pending_limits.rs"]
mod pending_limits;
#[path = "execution/describe_actions.rs"]
mod describe_actions;
#[path = "execution/run_deadlines.rs"]
mod run_deadlines;
#[path = "execution/workflow_stream_bounds.rs"]
mod workflow_stream_bounds;
#[path = "execution/workflow_stream_directives.rs"]
mod workflow_stream_directives;
#[path = "execution/operator_dashboard.rs"]
mod operator_dashboard;
#[path = "execution/waterline_reads.rs"]
mod waterline_reads;
#[path = "execution/nexus_operations.rs"]
mod nexus_operations;
#[path = "execution/service_endpoints.rs"]
mod service_endpoints;
#[path = "execution/service_calls.rs"]
mod service_calls;
#[path = "execution/authored_service_calls.rs"]
mod authored_service_calls;
#[path = "execution/workflow_service_calls.rs"]
mod workflow_service_calls;
#[path = "execution/activity_service_calls.rs"]
mod activity_service_calls;
#[path = "execution/carrier_service_calls.rs"]
mod carrier_service_calls;
#[path = "execution/service_call_cancellation.rs"]
mod service_call_cancellation;
#[path = "execution/nexus_contract.rs"]
mod nexus_contract;
#[path = "execution/task_queue_build_ids.rs"]
mod task_queue_build_ids;
#[path = "execution/start_timeouts.rs"]
mod start_timeouts;

#[path = "execution/activity_metadata.rs"]
mod activity_metadata;
#[path = "execution/activity_results.rs"]
mod activity_results;
#[path = "execution/activity_resume_context.rs"]
mod activity_resume_context;

#[path = "execution/history_budget.rs"]
mod history_budget;
#[path = "execution/run_observation.rs"]
mod run_observation;
#[path = "execution/run_observation_active_summaries.rs"]
mod run_observation_active_summaries;
#[path = "execution/run_observation_children.rs"]
mod run_observation_children;
#[path = "execution/run_observation_conditions.rs"]
mod run_observation_conditions;
#[path = "execution/run_observation_signals.rs"]
mod run_observation_signals;
#[path = "execution/run_observation_summaries.rs"]
mod run_observation_summaries;
#[path = "execution/run_observation_timers.rs"]
mod run_observation_timers;
#[path = "execution/run_observation_updates.rs"]
mod run_observation_updates;

#[path = "execution/waiting_history.rs"]
mod waiting_history;

#[path = "execution/inputs_in_time.rs"]
mod inputs_in_time;
#[path = "execution/task_retry.rs"]
mod task_retry;
#[path = "execution/blocked_runs.rs"]
mod blocked_runs;

#[path = "execution/selections.rs"]
mod selections;

#[path = "execution/selection_pairs.rs"]
mod selection_pairs;

#[path = "execution/optional_parameters.rs"]
mod optional_parameters;
#[path = "execution/variadic_signals.rs"]
mod variadic_signals;

#[path = "execution/timed_signal_waits.rs"]
mod timed_signal_waits;

#[path = "execution/timed_condition_waits.rs"]
mod timed_condition_waits;


#[path = "execution/closed_wait_timeouts.rs"]
mod closed_wait_timeouts;

#[path = "execution/parallel_all.rs"]
mod parallel_all;
#[path = "execution/parallel_children.rs"]
mod parallel_children;
#[path = "execution/mixed_child_groups.rs"]
mod mixed_child_groups;

#[path = "execution/workflow_failures.rs"]
mod workflow_failures;

#[path = "execution/terminal_updates.rs"]
mod terminal_updates;

#[path = "execution/cooperative_updates.rs"]
mod cooperative_updates;

#[path = "execution/cooperative_children.rs"]
mod cooperative_children;

#[path = "execution/cooperative_child_resume.rs"]
mod cooperative_child_resume;

#[path = "execution/cooperative_child_independent.rs"]
mod cooperative_child_independent;

#[path = "execution/query_arguments.rs"]
mod query_arguments;
#[path = "execution/query_authority.rs"]
mod query_authority;

#[path = "execution/query_poll_requests.rs"]
mod query_poll_requests;

#[path = "execution/cross_kind_poll.rs"]
mod cross_kind_poll;

#[path = "execution/external_payloads.rs"]
mod external_payloads;

#[path = "execution/trace_carriers.rs"]
mod trace_carriers;


#[path = "execution/workflow_poll_requests.rs"]
mod workflow_poll_requests;

#[path = "execution/worker_without_a_record.rs"]
mod worker_without_a_record;
#[path = "execution/worker_poll_fence.rs"]
mod worker_poll_fence;
#[path = "execution/activity_cancellation_ack.rs"]
mod activity_cancellation_ack;
#[path = "execution/abandoned_activities.rs"]
mod abandoned_activities;

#[path = "execution/route_coverage.rs"]
mod route_coverage;

#[path = "execution/worker_session_ends.rs"]
mod worker_session_ends;

#[path = "execution/worker_sessions.rs"]
mod worker_sessions;

#[path = "execution/workflow_import_fences.rs"]
mod workflow_import_fences;
#[path = "execution/workflow_import_live_run.rs"]
mod workflow_import_live_run;
#[path = "execution/workflow_import_open_runs.rs"]
mod workflow_import_open_runs;
#[path = "execution/workflow_import_unknown_events.rs"]
mod workflow_import_unknown_events;

#[path = "execution/large_command_batches.rs"]
mod large_command_batches;
#[path = "execution/many_updates.rs"]
mod many_updates;

#[path = "execution/query_argument_routing.rs"]
mod query_argument_routing;

#[path = "execution/query_contract_arguments.rs"]
mod query_contract_arguments;

#[path = "execution/close_inventory.rs"]
mod close_inventory;

#[path = "execution/start_search_attributes.rs"]
mod start_search_attributes;
#[path = "execution/worker_error_bodies.rs"]
mod worker_error_bodies;
#[path = "execution/child_descriptions.rs"]
mod child_descriptions;
#[path = "execution/child_retries.rs"]
mod child_retries;
#[path = "execution/child_supervision.rs"]
mod child_supervision;
#[path = "execution/deep_json_bodies.rs"]
mod deep_json_bodies;
#[path = "execution/key_order.rs"]
mod key_order;
#[path = "execution/activity_result_repeats.rs"]
mod activity_result_repeats;
#[path = "execution/task_fairness.rs"]
mod task_fairness;
#[path = "execution/worker_protocol_envelope.rs"]
mod worker_protocol_envelope;
#[path = "execution/child_start_turn.rs"]
mod child_start_turn;
#[path = "execution/signal_external.rs"]
mod signal_external;
#[cfg(debug_assertions)]
#[path = "execution/outcome_turn_inputs.rs"]
mod outcome_turn_inputs;
#[cfg(debug_assertions)]
#[path = "execution/workflow_import_event_types.rs"]
mod workflow_import_event_types;
#[path = "execution/carried_polls.rs"]
mod carried_polls;
#[path = "execution/capabilities_digest.rs"]
mod capabilities_digest;
#[path = "execution/cluster_info_envelope.rs"]
mod cluster_info_envelope;
#[path = "execution/continuations_v1.rs"]
mod continuations_v1;
#[path = "execution/continuation_tail.rs"]
mod continuation_tail;
#[path = "execution/continuations_v2.rs"]
mod continuations_v2;

#[path = "execution/workflow_poll_clock.rs"]
mod workflow_poll_clock;
#[path = "execution/prometheus_exposition.rs"]
mod prometheus_exposition;
#[path = "execution/signal_with_start.rs"]
mod signal_with_start;
#[path = "execution/update_deadlocks.rs"]
mod update_deadlocks;
#[path = "execution/same_run_workflow_claims.rs"]
mod same_run_workflow_claims;
#[path = "execution/nul_characters.rs"]
mod nul_characters;
#[path = "execution/json_levels.rs"]
mod json_levels;
#[path = "execution/payload_levels.rs"]
mod payload_levels;
#[path = "execution/local_activity_errors.rs"]
mod local_activity_errors;
#[path = "execution/report_columns.rs"]
mod report_columns;
#[path = "execution/open_run_summaries.rs"]
mod open_run_summaries;

/// The Server's wall-clock windows that a test can outlast on a slow runner,
/// with the value this binary opens its runtimes with. A registration counts
/// as fresh for 30 seconds after its last heartbeat, and a workflow task is
/// leased for 60 seconds. A test that registers once and holds its task while
/// it sweeps tables or waits on timers can run past either window when the
/// machine is oversubscribed, and the Server then correctly answers
/// `stale_worker_registration` or `lease_expired`. Those answers are not what
/// such a test is about, so the binary gives both windows ten minutes.
///
/// A test whose outcome depends on the Server's own windows runs inside
/// [`server_windows`] instead. Tests that age a heartbeat or a lease to a
/// fixed past instant (`2000-01-01`) or an hour back, or that delete or
/// replace a registration, see the same outcome with either value.
const WIDENED_SERVER_WINDOWS: [(&str, &str); 2] = [
    ("DW_WORKER_STALE_AFTER_SECONDS", "600"),
    ("DW_WORKFLOW_TASK_TIMEOUT", "600"),
];

/// Set by [`server_windows`] for its child process, which keeps the Server's
/// default windows.
const SERVER_WINDOWS_CHILD: &str = "DW_EXECUTION_SERVER_WINDOWS";

/// Widens the windows before `main`, while the process still has one thread:
/// setting the environment later would race the test threads that read it.
/// Every runtime the binary opens, its `Store` and scheduler included, reads
/// the same values. A window already set in the environment is kept, so
/// `DW_WORKER_STALE_AFTER_SECONDS=30 execution` runs the suite with the
/// Server's own windows. Other platforms run with the Server's defaults.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,__mod_init_func"))]
static WIDEN_SERVER_WINDOWS: extern "C" fn() = {
    extern "C" fn widen() {
        if std::env::var_os(SERVER_WINDOWS_CHILD).is_some() {
            return;
        }
        for (name, seconds) in WIDENED_SERVER_WINDOWS {
            if std::env::var_os(name).is_none() {
                // SAFETY: this runs from the loader's initializer list, before
                // `main` and before any other thread exists.
                unsafe { std::env::set_var(name, seconds) };
            }
        }
    }
    widen
};

/// Runs `test` (its path in this binary, as `module::name`) again in a child
/// process that opens its runtimes with the Server's default windows, whatever
/// the parent's environment sets them to, and returns `false` once the child
/// passed. In the child it returns `true`, so the test body runs there. A test
/// whose outcome depends on how long a registration stays fresh or a task
/// stays leased starts with `if !server_windows("module::name") { return; }`.
///
/// The child is this binary, filtered to the one test, so it sees the same
/// backend configuration (`DW_EXECUTION_POSTGRES_URL` and the like).
fn server_windows(test: &str) -> bool {
    if std::env::var_os(SERVER_WINDOWS_CHILD).is_some() {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test, "--nocapture", "--test-threads=1"]).env(SERVER_WINDOWS_CHILD, "1");
    for (name, _) in WIDENED_SERVER_WINDOWS {
        command.env_remove(name);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{test} with the Server's windows\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn the_suite_widens_the_server_windows_and_a_child_keeps_the_defaults() {
    if !server_windows("the_suite_widens_the_server_windows_and_a_child_keeps_the_defaults") {
        if cfg!(any(target_os = "linux", target_vendor = "apple")) {
            for (name, seconds) in WIDENED_SERVER_WINDOWS {
                assert!(std::env::var_os(name).is_some(), "{name} is {seconds} unless the caller set it");
            }
        }
        return;
    }
    for (name, _) in WIDENED_SERVER_WINDOWS {
        assert_eq!(std::env::var_os(name), None, "{name}");
    }
}

enum TestDatabase {
    Sqlite(tempfile::TempDir),
    Postgres {
        options: Box<PgConnectOptions>,
        url: String,
    },
    MySql {
        options: Box<MySqlConnectOptions>,
        url: String,
    },
}

struct PostgresPhase {
    log: File,
    operation: &'static str,
    id: u64,
}

impl PostgresPhase {
    fn begin(operation: &'static str) -> Option<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::var_os("DW_EXECUTION_POSTGRES_PHASE_LOG")?;
        let log = OpenOptions::new().append(true).open(path).ok()?;
        let mut phase = Self { log, operation, id: NEXT_ID.fetch_add(1, Ordering::Relaxed) };
        phase.record("start");
        Some(phase)
    }

    fn record(&mut self, boundary: &str) {
        let timestamp = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f");
        // A single append keeps concurrent test threads from interleaving rows.
        let row = format!("{timestamp}\t{}\t{}\t{boundary}\n", self.id, self.operation);
        let _ = self.log.write_all(row.as_bytes());
    }
}

impl Drop for PostgresPhase {
    fn drop(&mut self) {
        self.record("finish");
    }
}

/// Server #1204: a test that never calls `remove` still drops its database.
/// Every database left on the shard's server kept its tables in the server's
/// memory, so a long shard brought a 1 GiB MariaDB toward its memory limit and
/// stalled later tests' transitions past the pool's acquisition deadline.
impl Drop for TestDatabase {
    fn drop(&mut self) {
        let (url, postgres) = match self {
            Self::Sqlite(_) => return,
            Self::Postgres { url, .. } if url.is_empty() => return,
            Self::Postgres { url, .. } => (std::mem::take(url), true),
            Self::MySql { url, .. } => (url.clone(), false),
        };
        let cleanup = move || -> Result<(), String> {
            let _phase = if postgres { PostgresPhase::begin("teardown") } else { None };
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?;
            runtime.block_on(async {
                if postgres {
                    return Postgres::force_drop_database(&url).await.map_err(|error| error.to_string());
                }
                force_drop_mysql_database(&url).await
            })
        };
        if postgres && let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // PostgreSQL DROP DATABASE waits for all backends to acknowledge a
            // barrier. Joining here can freeze a current-thread test runtime
            // before it finishes or cancels another connection's authentication.
            // Confirm the blocking task started so Tokio waits for it at shutdown.
            let (started, wait) = std::sync::mpsc::channel();
            runtime.spawn_blocking(move || {
                let _ = started.send(());
                if let Err(error) = cleanup() {
                    eprintln!("test_database_drop_failed: {error}");
                }
            });
            if wait.recv().is_err() {
                eprintln!("test_database_drop_failed: cleanup task did not start");
            }
        } else {
            let dropped = std::thread::spawn(cleanup)
                .join()
                .unwrap_or_else(|_| Err("drop thread panicked".into()));
            if let Err(error) = dropped {
                eprintln!("test_database_drop_failed: {error}");
            }
        }
    }
}

/// The MySQL-family counterpart of PostgreSQL's `force_drop_database`.
///
/// A test that ends without closing its runtime leaves that runtime's pooled
/// sessions on the server, sometimes inside a transaction. A plain `DROP
/// DATABASE` then waits for their metadata locks while holding exclusive locks
/// on the tables it already took. MariaDB filters `information_schema.TRIGGERS`
/// by `TRIGGER_SCHEMA` only after reading every schema, so the runtime
/// catalog check of the other test running in parallel waited behind it.
/// Ending this database's idle sessions first lets the drop finish at once;
/// the bounded lock wait and the retries cover a session that is busy or
/// reconnects in between. Only idle sessions are ended: while another test's
/// session reads that `TRIGGERS` scan, MariaDB lists it under each schema it
/// visits, so a busy session showing this database may not be this test's.
async fn force_drop_mysql_database(url: &str) -> Result<(), String> {
    use sqlx::Connection;
    let options = MySqlConnectOptions::from_str(url).map_err(|error| error.to_string())?;
    let name = options.get_database().unwrap_or_default().replace('`', "");
    let mut connection = sqlx::MySqlConnection::connect_with(&options.database("information_schema"))
        .await.map_err(|error| error.to_string())?;
    sqlx::raw_sql("SET SESSION lock_wait_timeout=3").execute(&mut connection).await.map_err(|error| error.to_string())?;
    let mut attempts = 0;
    loop {
        attempts += 1;
        let sessions: Vec<i64> = sqlx::query_scalar(
            "SELECT CAST(ID AS SIGNED) FROM information_schema.PROCESSLIST WHERE DB=? AND COMMAND='Sleep' AND ID<>CONNECTION_ID()")
            .bind(&name)
            .fetch_all(&mut connection).await.map_err(|error| error.to_string())?;
        if !sessions.is_empty() {
            eprintln!("test_database_drop_ended_sessions: {name} {sessions:?}");
        }
        for id in sessions {
            // A session that ended on its own meanwhile is already gone.
            let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("KILL CONNECTION {id}"))).execute(&mut connection).await;
        }
        match sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS `{name}`")))
            .execute(&mut connection).await
        {
            Ok(_) => return Ok(()),
            Err(error) if attempts < 3 => eprintln!("test_database_drop_retry: {error}"),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// The rows of a two-column text query, written for each backend.
async fn text_rows(database: &TestDatabase, sqlite: &str, postgres: &str, mysql: &str) -> Vec<(String, String)> {
    match database {
        TestDatabase::Sqlite(dir) => {
            let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", dir.path().join("runtime.sqlite").display())).await.unwrap();
            let rows = sqlx::query_as(sqlx::AssertSqlSafe(sqlite.to_owned())).fetch_all(&pool).await.unwrap();
            pool.close().await;
            rows
        }
        TestDatabase::Postgres { options, .. } => {
            let pool = sqlx::postgres::PgPoolOptions::new().connect_with(options.as_ref().clone()).await.unwrap();
            let rows = sqlx::query_as(sqlx::AssertSqlSafe(postgres.to_owned())).fetch_all(&pool).await.unwrap();
            pool.close().await;
            rows
        }
        TestDatabase::MySql { options, .. } => {
            let pool = sqlx::mysql::MySqlPoolOptions::new().connect_with(options.as_ref().clone()).await.unwrap();
            let rows = sqlx::query_as(sqlx::AssertSqlSafe(mysql.to_owned())).fetch_all(&pool).await.unwrap();
            pool.close().await;
            rows
        }
    }
}

async fn turn_inputs(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(database,
        "SELECT CAST(history_sequence AS TEXT),CAST(turn_sequence AS TEXT) FROM dw_workflow_turn_inputs ORDER BY history_sequence",
        "SELECT history_sequence::text,turn_sequence::text FROM dw_workflow_turn_inputs ORDER BY history_sequence",
        "SELECT CAST(history_sequence AS CHAR),CAST(turn_sequence AS CHAR) FROM dw_workflow_turn_inputs ORDER BY history_sequence").await
}

/// Every table of the test database, by name, with its row count.
///
/// Whether this run of the suite defers run summaries (Server #1683).
pub(crate) fn async_run_summary() -> bool {
    std::env::var("DW_ASYNC_RUN_SUMMARY")
        .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

/// With `DW_ASYNC_RUN_SUMMARY` every node projects run summaries just after
/// its commits. Wait, at most 2 s, until no node has a projection pending:
/// the projector deletes a run's outbox rows in the transaction that writes
/// its summary. A database without the outbox (SQLite ignores the setting;
/// an upgrade source has no Native schema) has nothing to wait for.
pub(crate) async fn summaries_settled(database: &TestDatabase) {
    if !async_run_summary() {
        return;
    }
    const PENDING: &str = "SELECT COUNT(*) FROM dw_run_summary_outbox";
    for _ in 0..40 {
        let pending: Option<i64> = match database {
            TestDatabase::Sqlite(_) => return,
            TestDatabase::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new().connect_with(options.as_ref().clone()).await.unwrap();
                let pending = sqlx::query_scalar(PENDING).fetch_one(&pool).await.ok();
                pool.close().await;
                pending
            }
            TestDatabase::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new().connect_with(options.as_ref().clone()).await.unwrap();
                let pending = sqlx::query_scalar(PENDING).fetch_one(&pool).await.ok();
                pool.close().await;
                pending
            }
        };
        if !pending.is_some_and(|count| count > 0) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Base tables only, as SQLite's `type='table'` already lists.
async fn table_counts(database: &TestDatabase) -> Vec<(String, i64)> {
    let tables = text_rows(database,
        "SELECT name, name FROM sqlite_master WHERE type='table' ORDER BY name",
        "SELECT table_name::text, table_name::text FROM information_schema.tables WHERE table_schema='public' AND table_type='BASE TABLE' ORDER BY 1",
        "SELECT CAST(table_name AS CHAR), CAST(table_name AS CHAR) FROM information_schema.tables WHERE table_schema=DATABASE() AND table_type='BASE TABLE' ORDER BY 1").await;
    if tables.is_empty() {
        return Vec::new();
    }
    // Count once the summary projector is idle, so a snapshot is not taken
    // halfway through its work.
    summaries_settled(database).await;
    // One statement on one connection. A connection per table made each
    // sweep take seconds on PostgreSQL, long enough for tests that sweep
    // between a claim and its completion to outlast their leases.
    let union = |cast: &str| tables.iter()
        .map(|(table, _)| format!("SELECT '{table}', CAST(COUNT(*) AS {cast}) FROM {table}"))
        .collect::<Vec<_>>().join(" UNION ALL ");
    let counted: std::collections::HashMap<String, String> =
        text_rows(database, &union("TEXT"), &union("TEXT"), &union("CHAR")).await.into_iter().collect();
    assert_eq!(counted.len(), tables.len(), "every table counted once");
    tables.into_iter().map(|(table, _)| {
        let count = counted[&table].parse().unwrap();
        (table, count)
    }).collect()
}

/// Runs a test's own statement. Beside a running Server, the database may end
/// it to resolve a deadlock. It has changed nothing then and runs again. Of
/// several statements the first ones may have stayed, so those don't.
async fn despite_deadlocks<T, F: Future<Output = Result<T, sqlx::Error>>>(sql: &str, run: impl Fn() -> F) {
    let single = !sql.trim_end().trim_end_matches(';').contains(';');
    for left in (0..5).rev() {
        match run().await {
            Ok(_) => return,
            Err(sqlx::Error::Database(error)) if single && left > 0 && matches!(error.code().as_deref(), Some("40001" | "40P01")) => {}
            Err(error) => panic!("{sql}: {error}"),
        }
    }
}

impl TestDatabase {
    async fn new() -> Self {
        assert!(
            !(std::env::var_os("DW_EXECUTION_POSTGRES_URL").is_some()
                && std::env::var_os("DW_EXECUTION_MYSQL_URL").is_some()),
            "Select one execution backend per run"
        );
        if let Ok(url) = std::env::var("DW_EXECUTION_MYSQL_URL") {
            let name = format!(
                "dw_execution_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            );
            let options = MySqlConnectOptions::from_str(&url)
                .unwrap()
                .database(&name)
                .timezone(Some("+00:00".into()));
            let url = options.to_url_lossy().to_string();
            MySql::create_database(&url).await.unwrap();
            return Self::MySql {
                options: Box::new(options),
                url,
            };
        }
        match std::env::var("DW_EXECUTION_POSTGRES_URL") {
            Ok(url) => {
                let name = format!(
                    "dw_execution_{}",
                    ulid::Ulid::new().to_string().to_lowercase()
                );
                let options = PgConnectOptions::from_str(&url).unwrap().database(&name);
                let url = options.to_url_lossy().to_string();
                let _phase = PostgresPhase::begin("create");
                Postgres::create_database(&url).await.unwrap();
                Self::Postgres {
                    options: Box::new(options),
                    url,
                }
            }
            Err(_) => Self::Sqlite(tempfile::tempdir().unwrap()),
        }
    }

    async fn open(&self) -> Result<Runtime, durable_workflow_server::runtime::RuntimeError> {
        self.open_with_token("test-token").await
    }

    /// Opens the runtime with another `DW_AUTH_TOKEN`.
    async fn open_with_token(&self, token: &str) -> Result<Runtime, durable_workflow_server::runtime::RuntimeError> {
        match self {
            Self::Sqlite(dir) => {
                Runtime::open(
                    dir.path().join("runtime.sqlite").to_str().unwrap(),
                    token.into(),
                )
                .await
            }
            Self::Postgres { options, .. } => {
                let _phase = PostgresPhase::begin("open-runtime");
                let mut options = options.as_ref().clone();
                // The hosted execution cells reach the same fixture database over a
                // separate route so PostgreSQL can identify runtime connections before login.
                if let Ok(host) = std::env::var("DW_EXECUTION_POSTGRES_RUNTIME_HOST") {
                    options = options.host(&host);
                }
                Runtime::open_postgres(
                    options,
                    token.into(),
                )
                .await
            }
            Self::MySql { options, .. } => {
                Runtime::open_mysql(
                    options.as_ref().clone(),
                    token.into(),
                )
                .await
            }
        }
    }

    /// Opens the runtime with these invocable carriers in place of
    /// `DW_INVOCABLE_CARRIERS_PATH`'s, set before its recovery loop starts.
    async fn open_with_carriers(
        &self,
        carriers: durable_workflow_server::runtime::InvocableCarriers,
    ) -> Result<Runtime, durable_workflow_server::runtime::RuntimeError> {
        match self {
            Self::Sqlite(dir) => {
                Runtime::open_with_invocable_carriers(
                    dir.path().join("runtime.sqlite").to_str().unwrap(),
                    "test-token".into(),
                    carriers,
                )
                .await
            }
            Self::Postgres { options, .. } => {
                let mut options = options.as_ref().clone();
                if let Ok(host) = std::env::var("DW_EXECUTION_POSTGRES_RUNTIME_HOST") {
                    options = options.host(&host);
                }
                Runtime::open_postgres_with_invocable_carriers(options, "test-token".into(), carriers)
                    .await
            }
            Self::MySql { options, .. } => {
                Runtime::open_mysql_with_invocable_carriers(
                    options.as_ref().clone(),
                    "test-token".into(),
                    carriers,
                )
                .await
            }
        }
    }

    async fn failure_count(&self, activity_id: &str, failure_id: &str, non_retryable: bool) -> i64 {
        let query = "SELECT COUNT(*) FROM workflow_failures WHERE source_id=$1 AND id=$2 AND non_retryable=$3 AND source_kind='activity_execution' AND propagation_kind='activity' AND failure_category='activity' AND handled=false";
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                let count = sqlx::query_scalar(query)
                    .bind(activity_id)
                    .bind(failure_id)
                    .bind(non_retryable)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar(query)
                    .bind(activity_id)
                    .bind(failure_id)
                    .bind(non_retryable)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_failures WHERE source_id=? AND id=? AND non_retryable=? AND source_kind='activity_execution' AND propagation_kind='activity' AND failure_category='activity' AND handled=false")
                    .bind(activity_id)
                    .bind(failure_id)
                    .bind(non_retryable)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
        }
    }

    async fn cancellation_failure_count(&self, run: &str, failure: &str) -> i64 {
        self.terminal_failure_count(run, failure, "cancelled").await
    }

    async fn terminal_failure_count(&self, run: &str, failure: &str, kind: &str) -> i64 {
        let query = "SELECT COUNT(*) FROM workflow_failures WHERE workflow_run_id=$1 AND source_id=$2 AND id=$3 AND source_kind='workflow_run' AND propagation_kind=$4 AND failure_category=$5 AND handled=false";
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                let count = sqlx::query_scalar(query)
                    .bind(run)
                    .bind(run)
                    .bind(failure)
                    .bind(kind)
                    .bind(kind)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar(query)
                    .bind(run)
                    .bind(run)
                    .bind(failure)
                    .bind(kind)
                    .bind(kind)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_failures WHERE workflow_run_id=? AND source_id=? AND id=? AND source_kind='workflow_run' AND propagation_kind=? AND failure_category=? AND handled=false")
                    .bind(run).bind(run).bind(failure).bind(kind).bind(kind).fetch_one(&pool).await.unwrap();
                pool.close().await;
                count
            }
        }
    }

    async fn timer_task_states(&self, run: &Value) -> Vec<(String, String)> {
        let query = "SELECT id,status FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='timer' ORDER BY id";
        let run = run.as_str().unwrap();
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                let rows = sqlx::query_as(query)
                    .bind(run)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                rows
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let rows = sqlx::query_as(query)
                    .bind(run)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                rows
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let rows = sqlx::query_as("SELECT id,status FROM workflow_tasks WHERE workflow_run_id=? AND task_type='timer' ORDER BY id").bind(run).fetch_all(&pool).await.unwrap();
                pool.close().await;
                rows
            }
        }
    }

    async fn update_failure_count(&self, command: &str, failure: &str) -> i64 {
        let query = "SELECT COUNT(*) FROM workflow_failures WHERE source_id=$1 AND id=$2 AND source_kind='workflow_command' AND propagation_kind='update' AND failure_category='application' AND non_retryable=true AND handled=false";
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                let count = sqlx::query_scalar(query)
                    .bind(command)
                    .bind(failure)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar(query)
                    .bind(command)
                    .bind(failure)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_failures WHERE source_id=? AND id=? AND source_kind='workflow_command' AND propagation_kind='update' AND failure_category='application' AND non_retryable=true AND handled=false")
                    .bind(command).bind(failure).fetch_one(&pool).await.unwrap();
                pool.close().await;
                count
            }
        }
    }

    async fn cancellation_failure_message(&self, failure: &str) -> String {
        let query = "SELECT message FROM workflow_failures WHERE id=$1";
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                let message = sqlx::query_scalar(query)
                    .bind(failure)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                message
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let message = sqlx::query_scalar(query)
                    .bind(failure)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                message
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let message =
                    sqlx::query_scalar("SELECT message FROM workflow_failures WHERE id=?")
                        .bind(failure)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                pool.close().await;
                message
            }
        }
    }

    /// The longest text in each of these columns of a table: in characters, or
    /// in bytes if the flag is set.
    async fn longest(&self, table: &str, columns: &[(String, bool)]) -> Vec<i64> {
        let quote = if matches!(self, Self::MySql { .. }) { '`' } else { '"' };
        let parts: Vec<_> = columns.iter().map(|(column, bytes)| {
            let column = format!("{quote}{column}{quote}");
            let length = match self {
                Self::Sqlite(_) if *bytes => format!("LENGTH(CAST({column} AS BLOB))"),
                Self::Sqlite(_) => format!("LENGTH({column})"),
                Self::Postgres { .. } if *bytes => format!("OCTET_LENGTH({column}::text)"),
                Self::Postgres { .. } => format!("CHAR_LENGTH({column}::text)"),
                Self::MySql { .. } if *bytes => format!("OCTET_LENGTH({column})"),
                Self::MySql { .. } => format!("CHAR_LENGTH({column})"),
            };
            let whole = if matches!(self, Self::MySql { .. }) { "SIGNED" } else { "BIGINT" };
            format!("CAST(COALESCE(MAX({length}),0) AS {whole})")
        }).collect();
        let query = sqlx::AssertSqlSafe(format!("SELECT {} FROM {quote}{table}{quote}", parts.join(",")));
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", dir.path().join("runtime.sqlite").display())).await.unwrap();
                let row = sqlx::query(query).fetch_one(&pool).await.unwrap();
                pool.close().await;
                (0..columns.len()).map(|index| sqlx::Row::get(&row, index)).collect()
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new().connect_with(options.as_ref().clone()).await.unwrap();
                let row = sqlx::query(query).fetch_one(&pool).await.unwrap();
                pool.close().await;
                (0..columns.len()).map(|index| sqlx::Row::get(&row, index)).collect()
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new().connect_with(options.as_ref().clone()).await.unwrap();
                let row = sqlx::query(query).fetch_one(&pool).await.unwrap();
                pool.close().await;
                (0..columns.len()).map(|index| sqlx::Row::get(&row, index)).collect()
            }
        }
    }

    async fn execute(&self, statement: impl sqlx::SqlSafeStr) {
        // A test's direct write lands after the projections of what it did
        // before, as it did when summaries were projected at commit.
        summaries_settled(self).await;
        let statement = statement.into_sql_str();
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::query(statement).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                despite_deadlocks(statement.as_str(), || sqlx::query(statement.clone()).execute(&pool)).await;
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                // MySQL excludes CREATE TRIGGER from binary prepared
                // statements. Test setup has no bindings and uses text SQL.
                despite_deadlocks(statement.as_str(), || sqlx::raw_sql(statement.clone()).execute(&pool)).await;
                pool.close().await;
            }
        }
    }

    async fn timer_cancellation_belongs_to(&self, task_id: &str) -> bool {
        const QUERY: &str = "SELECT COUNT(*) FROM workflow_history_events WHERE event_type='TimerCancelled' AND workflow_task_id=$1 AND workflow_command_id IS NULL";
        macro_rules! check {
            ($pool:expr,$query:expr) => {{
                let pool = $pool;
                let count: i64 = sqlx::query_scalar($query)
                    .bind(task_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count == 1
            }};
        }
        match self {
            Self::Sqlite(dir) => check!(
                sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap(),
                QUERY
            ),
            Self::Postgres { options, .. } => check!(
                sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap(),
                QUERY
            ),
            Self::MySql { options, .. } => check!(
                sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap(),
                "SELECT COUNT(*) FROM workflow_history_events WHERE event_type='TimerCancelled' AND workflow_task_id=? AND workflow_command_id IS NULL"
            ),
        }
    }

    /// Drops the database now and fails the test if it cannot.
    async fn remove(mut self) {
        match &mut self {
            Self::Postgres { url, .. } => {
                let _phase = PostgresPhase::begin("explicit-drop");
                Postgres::force_drop_database(url).await.unwrap();
                url.clear();
            }
            Self::MySql { url, .. } => MySql::drop_database(url).await.unwrap(),
            Self::Sqlite(_) => {}
        }
    }

    async fn replace_history_payload(&self, payload: Value) {
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::query("UPDATE workflow_history_events SET payload=$1 WHERE sequence=1")
                    .bind(payload.to_string())
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query("UPDATE workflow_history_events SET payload=$1 WHERE sequence=1")
                    .bind(sqlx::types::Json(payload))
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query("UPDATE workflow_history_events SET payload=? WHERE sequence=1")
                    .bind(sqlx::types::Json(payload))
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
        }
    }

    async fn set_availability(&self, kind: &str, value: chrono::DateTime<chrono::Utc>) {
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::query("UPDATE workflow_tasks SET available_at=$1 WHERE task_type=$2")
                    .bind(value.format("%Y-%m-%d %H:%M:%S%.6f").to_string())
                    .bind(kind)
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query("UPDATE workflow_tasks SET available_at=$1 WHERE task_type=$2")
                    .bind(value.naive_utc())
                    .bind(kind)
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query("UPDATE workflow_tasks SET available_at=? WHERE task_type=?")
                    .bind(value)
                    .bind(kind)
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
        }
    }

    async fn set_time(&self, started_at: bool, value: &str) {
        let statement = if started_at {
            "UPDATE workflow_runs SET started_at=$1"
        } else {
            "UPDATE workflow_tasks SET lease_expires_at=$1"
        };
        let value = chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .naive_utc();
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::query(statement)
                    // The frozen PHP Workflow models store microsecond SQL
                    // timestamps. Ordinary PHP/native databases stay separate;
                    // this reproduces only that representation in native data.
                    .bind(value.format("%Y-%m-%d %H:%M:%S%.6f").to_string())
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query(statement)
                    .bind(value)
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let statement = if started_at {
                    "UPDATE workflow_runs SET started_at=?"
                } else {
                    "UPDATE workflow_tasks SET lease_expires_at=?"
                };
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query(statement)
                    .bind(value)
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
        }
    }
}

/// `HistoryController::eventPrincipal`: the principal fields of an event's
/// command snapshot, or null.
fn event_principal(payload: &Value) -> Value {
    let mut principal = serde_json::Map::new();
    for (field, key) in [("principal_type", "type"), ("principal_id", "id"), ("principal_label", "label")] {
        if let Some(value) = payload["command"][field].as_str().filter(|value| !value.is_empty()) {
            principal.insert(key.into(), json!(value));
        }
    }
    if principal.is_empty() { Value::Null } else { Value::Object(principal) }
}

#[tokio::test]
async fn simultaneous_starts_and_completions_commit_one_durable_outcome() {
    let database = TestDatabase::new().await;
    let node_a = database.open().await.unwrap();
    let node_b = database.open().await.unwrap();
    let app_a = router(node_a.clone());
    let app_b = router(node_b.clone());
    let body = json!({"workflow_id":"concurrent","workflow_type":"echo","task_queue":"test","input":envelope(Payload::Null)});
    let (a, b) = tokio::join!(
        request(&app_a, "POST", "/api/workflows", body.clone()),
        request(&app_b, "POST", "/api/workflows", body)
    );
    assert!(
        matches!(
            (a.0, b.0),
            (StatusCode::CREATED, StatusCode::CONFLICT)
                | (StatusCode::CONFLICT, StatusCode::CREATED)
        ),
        "{a:?} {b:?}"
    );
    register(&app_a, "worker", json!(["echo"]), json!([])).await;
    let task = poll(&app_a, "worker", "workflow").await;
    let body = completion(
        &task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9))}]),
    );
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let (a, b) = tokio::join!(
        request(&app_a, "POST", &path, body.clone()),
        request(&app_b, "POST", &path, body)
    );
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK), "{a:?} {b:?}");
    assert_ne!(a.1["recorded"], b.1["recorded"]);
    let history = request(
        &app_a,
        "GET",
        &format!(
            "/api/workflows/concurrent/runs/{}/history",
            task["run_id"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    // The losing start is refused on the winner's run, as in PHP.
    assert_eq!(history.1["events"].as_array().unwrap().len(), 4);
    assert_eq!(history.1["events"][2]["event_type"], "StartRejected");
    assert_eq!(history.1["events"][3]["event_type"], "WorkflowCompleted");
    node_a.close().await;
    node_b.close().await;
    database.remove().await;
}

#[tokio::test]
async fn history_budget_counts_utf8_bytes_before_hydration() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "utf8-budget").await;
    database
        .replace_history_payload(json!({"unicode":"界".repeat(3*1024*1024)}))
        .await;
    let history = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/utf8-budget/runs/{}/history",
            started["run_id"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    // 3 Mi characters are 9 MiB: the event has the page to itself.
    assert_eq!(history.0, StatusCode::OK, "{}", history.1["reason"]);
    assert_eq!(history.1["events"].as_array().unwrap().len(), 1);
    assert!(history.1["next_page_token"].is_string(), "{}", history.1["next_page_token"]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn stored_microseconds_survive_description_and_stale_lease_is_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    start(&app, "precision").await;
    database.set_time(true, "2026-01-02T03:04:05.123456Z").await;
    let description = request(&app, "GET", "/api/workflows/precision", Value::Null).await;
    assert_eq!(description.0, StatusCode::OK, "{}", description.1);
    let time = chrono::DateTime::parse_from_rfc3339(description.1["started_at"].as_str().unwrap())
        .unwrap();
    assert_eq!(time.timestamp_subsec_nanos(), 123456000);
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let task = poll(&app, "worker", "workflow").await;
    database
        .set_time(false, "2000-01-01T00:00:00.000001Z")
        .await;
    let outcome = request(
        &app,
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/complete",
            task["task_id"].as_str().unwrap()
        ),
        completion(
            &task,
            json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]),
        ),
    )
    .await;
    assert_eq!(outcome.0, StatusCode::CONFLICT, "{}", outcome.1);
    assert_eq!(outcome.1["reason"], "lease_expired");
    runtime.close().await;
    database.remove().await;
}

fn envelope(value: Payload) -> Value {
    json!({"codec": "avro", "blob": ValueCodec::new().unwrap().encode(&value).unwrap()})
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, method, path, body, "1.20").await
}

/// A worker's answer without the time it was made at, which a repeat of the
/// same answer doesn't share.
fn untimed(mut answer: (StatusCode, Value)) -> (StatusCode, Value) {
    let time = answer.1.as_object_mut().unwrap().remove("server_time").unwrap_or(Value::Null);
    assert!(time.as_str().is_some_and(|time| chrono::DateTime::parse_from_rfc3339(time).is_ok()), "no time: {answer:?}");
    answer
}

fn assert_poll_replay(first: &Value, repeated: &Value, message: &str) {
    let clock = |answer: &Value| {
        chrono::DateTime::parse_from_rfc3339(answer["server_time"].as_str().expect("poll observation clock")).unwrap()
    };
    assert!(clock(repeated) >= clock(first), "{message}");
    let mut replay = repeated.clone();
    replay["server_time"] = first["server_time"].clone();
    assert_eq!(replay, *first, "{message}");
}

/// `request`, for a body the published specs refuse on purpose: `why`
/// says what is invalid. The answer is still checked.
async fn request_refused(app: &Router, method: &str, path: &str, body: Value, why: &str) -> (StatusCode, Value) {
    request_protocol_with(app, method, path, body, "1.20", Some(why)).await
}

async fn request_protocol(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    worker_protocol: &str,
) -> (StatusCode, Value) {
    request_protocol_with(app, method, path, body, worker_protocol, None).await
}

async fn request_protocol_with(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    worker_protocol: &str,
    unchecked: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder();
    if let Some(why) = unchecked {
        req = req.header(published_schemas::UNCHECKED_REQUEST_HEADER, why);
    }
    let req = req
        .method(method)
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header(
            if path.starts_with("/api/worker/") {
                "x-durable-workflow-protocol-version"
            } else {
                "x-durable-workflow-control-plane-version"
            },
            if path.starts_with("/api/worker/") {
                worker_protocol
            } else {
                "2"
            },
        )
        .body(json_body(method, &body))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let header = response
        .headers()
        .get("x-durable-workflow-protocol-version")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    if path.starts_with("/api/worker/") {
        worker_envelope_sweep(method, path, status, header.as_deref(), &body);
    }
    (status, body)
}

/// `body` as a JSON request body. A read or delete without members sends
/// none, as clients do, since those operations declare no request body.
fn json_body(method: &str, body: &Value) -> Body {
    let empty = body.is_null() || body.as_object().is_some_and(serde_json::Map::is_empty);
    if empty && matches!(method, "GET" | "HEAD" | "DELETE") {
        return Body::empty();
    }
    Body::from(body.to_string())
}

/// Every worker-plane JSON object answer this suite sees carries the
/// `protocol_version` body member its header advertises, plus
/// `server_capabilities`, as PHP's `WorkerProtocol::json` guarantees
/// (server#1001). With `DW_WORKER_ENVELOPE_SWEEP` set to a file, each
/// answer's shape is also recorded there, for a before/after comparison.
fn worker_envelope_sweep(method: &str, path: &str, status: StatusCode, header: Option<&str>, body: &Value) {
    let Some(members) = body.as_object() else {
        return;
    };
    if let Ok(file) = std::env::var("DW_WORKER_ENVELOPE_SWEEP") {
        use std::io::Write;
        let route = path
            .split('/')
            .map(|segment| if segment.len() >= 20 && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') { "{id}" } else { segment })
            .collect::<Vec<_>>()
            .join("/");
        let route = route.split('?').next().unwrap_or_default();
        let mut keys: Vec<&String> = members.keys().collect();
        keys.sort();
        let record = json!({"method": method, "route": route, "status": status.as_u16(), "keys": keys,
            "protocol_version": members.get("protocol_version"),
            "server_capabilities": members.get("server_capabilities").map(|value| value.to_string())});
        // Tests run in parallel: one locked write per record keeps lines whole.
        static SWEEP_FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = SWEEP_FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out = std::fs::OpenOptions::new().create(true).append(true).open(file).unwrap();
        out.write_all(format!("{record}\n").as_bytes()).unwrap();
    }
    let version = if path == "/api/worker/register" && status == StatusCode::CREATED {
        if body["server_capabilities"]["workflow_task_turns"]["supported"] == true { "1.24" }
        else if body["server_capabilities"]["continue_as_new_target_build"] == true { "1.21" }
        else { "1.20" }
    } else { "1.20" };
    assert_eq!(header, Some(version), "{method} {path}: worker protocol header");
    assert_eq!(members.get("protocol_version").and_then(Value::as_str), header,
        "{method} {path} {status}: body protocol_version must echo the header: {body}");
    assert!(members.get("server_capabilities").is_some_and(Value::is_object),
        "{method} {path} {status}: body server_capabilities: {body}");
}

async fn register(app: &Router, worker: &str, workflows: Value, activities: Value) {
    assert_eq!(
        request(
            app,
            "POST",
            "/api/worker/register",
            json!({"worker_id": worker,"task_queue":"test",
        "runtime":"php","supported_workflow_types":workflows,"supported_activity_types":activities})
        )
        .await
        .0,
        StatusCode::CREATED
    );
}

async fn start(app: &Router, workflow: &str) -> Value {
    let (status,body) = request(app,"POST","/api/workflows",json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

async fn poll(app: &Router, worker: &str, kind: &str) -> Value {
    poll_with_timeout(app, worker, kind, 0).await
}

async fn poll_with_timeout(app: &Router, worker: &str, kind: &str, timeout_seconds: u64) -> Value {
    let (status, body) = request(
        app,
        "POST",
        &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":worker,
        "task_queue":"test","timeout_seconds":timeout_seconds}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Enables local external storage for `default` under `root` and uploads
/// `blob`, as a worker offloading a payload does; returns the
/// `{codec, external_payload}` envelope that names it.
async fn offloaded(app: &Router, root: &std::path::Path, blob: &str) -> Value {
    use sha2::Digest;
    let (status, body) = request(app, "PUT", "/api/namespaces/default/external-storage",
        json!({"driver":"local","enabled":true,"threshold_bytes":1024 * 1024,"config":{"uri":format!("file://{}",root.display())}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sha256: String = sha2::Sha256::digest(blob.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
    let response = app.clone().oneshot(Request::builder().method("POST").uri("/api/external-payloads/v1")
        .header("authorization", "Bearer test-token").header("x-namespace", "default")
        .header("content-type", "application/octet-stream")
        .header("x-durable-workflow-payload-codec", "avro")
        .header("x-durable-workflow-payload-size", blob.len().to_string())
        .header("x-durable-workflow-payload-sha256", sha256)
        .body(Body::from(blob.to_owned())).unwrap()).await.unwrap();
    let status = response.status();
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    json!({"codec":"avro","external_payload":body["reference"]})
}

fn completion(task: &Value, commands: Value) -> Value {
    json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":commands})
}

/// The workflow stays where it is, so the worker has nothing to record.
async fn still_waiting(app: &Router, task: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
    assert_eq!((status, body["outcome"].as_str()), (StatusCode::OK, Some("waiting_for_history")), "{body}");
}

async fn finish_task(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/complete",
            task["task_id"].as_str().unwrap()
        ),
        completion(task, commands),
    )
    .await
}

/// What a task applied when it was handed out: the messages at the end of its
/// history, in their order.
fn applied(task: &Value) -> Vec<&Value> {
    let mut messages: Vec<_> = task["history_events"].as_array().into_iter().flatten().rev()
        .take_while(|event| matches!(event["event_type"].as_str(), Some("SignalReceived" | "SignalApplied" | "UpdateAccepted"
            | "UpdateApplied" | "MessageCursorAdvanced" | "SelectionResolved" | "TimerCancelled" | "RepairRequested")))
        .filter(|event| matches!(event["event_type"].as_str(), Some("SignalApplied" | "UpdateApplied"))).collect();
    messages.reverse();
    messages
}

/// The updates that the task has to answer.
fn applied_updates(task: &Value) -> Vec<Value> {
    let events = || task["history_events"].as_array().into_iter().flatten();
    let answered = |id: &Value| events().any(|event| event["event_type"] == "UpdateCompleted" && &event["payload"]["update_id"] == id);
    events().filter(|event| event["event_type"] == "UpdateApplied").map(|event| &event["payload"]["update_id"])
        .filter(|id| !answered(id)).cloned().collect()
}

/// The first of them.
fn applied_update(task: &Value) -> Value {
    applied_updates(task).into_iter().next().unwrap_or_default()
}

/// An answer for each of the task's updates, then `commands`.
fn answering(task: &Value, commands: Value) -> Value {
    let mut all: Vec<_> = applied_updates(task).into_iter()
        .map(|update| json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)})).collect();
    all.extend(commands.as_array().unwrap().iter().cloned());
    json!(all)
}

/// The last signal that the task applied.
fn applied_signal(task: &Value) -> Value {
    applied(task).into_iter().rev().find(|event| event["event_type"] == "SignalApplied")
        .map(|event| event["payload"]["signal_id"].clone()).unwrap_or_default()
}

/// The wait that took that signal.
fn applied_wait(task: &Value) -> Value {
    applied(task).into_iter().rev().find(|event| event["event_type"] == "SignalApplied")
        .map(|event| event["payload"]["signal_wait_id"].clone()).unwrap_or_default()
}

/// That signal's arguments, as the caller sent them.
fn applied_arguments(task: &Value) -> Value {
    let signal = applied_signal(task);
    task["history_events"].as_array().into_iter().flatten()
        .find(|event| event["event_type"] == "SignalReceived" && event["payload"]["signal_id"] == signal)
        .map(|event| event["payload"]["arguments"].clone()).unwrap_or_default()
}

async fn run_history(app: &Router, workflow: &Value, run: &Value) -> Value {
    let (status, body) = request(
        app,
        "GET",
        &format!(
            "/api/workflows/{}/runs/{}/history",
            workflow.as_str().unwrap(),
            run.as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].clone()
}

fn child_command(value: i64) -> Value {
    json!({"type":"start_child_workflow","workflow_type":"child","arguments":envelope(Payload::Array(vec![Payload::Long(value)]))})
}

#[tokio::test]
async fn published_task_queue_survives_child_routing_and_parent_resumption() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (worker, queue, workflow_type) in [
        ("parent-worker", "parent-queue", "echo"),
        ("child-worker", "child-queue", "child"),
    ] {
        assert_eq!(
            request(
                &app,
                "POST",
                "/api/worker/register",
                json!({
                    "worker_id": worker, "task_queue": queue, "runtime": "php",
                    "supported_workflow_types": [workflow_type], "supported_activity_types": []
                })
            )
            .await
            .0,
            StatusCode::CREATED
        );
    }
    let (status, parent) = request(&app, "POST", "/api/workflows", json!({
        "workflow_id": "published-claim-queue", "workflow_type": "echo", "task_queue": "parent-queue",
        "input": envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{parent}");
    let (status, claim) = request(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"parent-worker", "task_queue":"parent-queue", "timeout_seconds":0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claim}");
    let original = &claim["task"];
    assert_eq!(
        original["task_queue"], "parent-queue",
        "published workflow claim queue"
    );
    let mut command = child_command(9007199254740993);
    command["queue"] = json!("child-queue");
    assert_eq!(
        finish_task(&app, original, json!([command])).await.0,
        StatusCode::OK
    );

    let (status, claim) = request(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"child-worker", "task_queue":"child-queue", "timeout_seconds":0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claim}");
    let child = &claim["task"];
    assert_eq!(
        child["task_queue"], "child-queue",
        "published child claim queue"
    );
    let child_run = child["run_id"].clone();
    assert_eq!(
        finish_task(
            &app,
            child,
            json!([{
                "type":"complete_workflow", "result":envelope(Payload::Long(9007199254740993))
            }])
        )
        .await
        .0,
        StatusCode::OK
    );

    let (status, claim) = request(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"parent-worker", "task_queue":"parent-queue", "timeout_seconds":0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claim}");
    let resumed = &claim["task"];
    assert_eq!(
        resumed["task_queue"], "parent-queue",
        "original parent resume queue"
    );
    assert_eq!(resumed["run_id"], parent["run_id"]);
    assert_eq!(resumed["child_workflow_run_id"], child_run);
    assert_eq!(
        finish_task(
            &app,
            resumed,
            json!([{
                "type":"complete_workflow", "result":envelope(Payload::Long(9007199254740993))
            }])
        )
        .await
        .0,
        StatusCode::OK
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn sequential_children_commit_original_links_results_and_one_parent_resumption() {
    let database = TestDatabase::new().await;
    let node_a = database.open().await.unwrap();
    let node_b = database.open().await.unwrap();
    let app_a = router(node_a.clone());
    let app_b = router(node_b.clone());
    register(&app_a, "parent-worker", json!(["echo"]), json!([])).await;
    let (status, body) = request(&app_b, "POST", "/api/worker/register", json!({"worker_id":"child-worker","task_queue":"test","runtime":"php","supported_workflow_types":["child"],"supported_activity_types":[],"workflow_command_contracts":{"child":{"signals":["finish"],"queries":[],"updates":[]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let parent = start(&app_a, "children").await;
    let mut parent_task = poll(&app_a, "parent-worker", "workflow").await;
    let mut original_children = Vec::new();
    for (index, value) in [9007199254740993_i64, 42].into_iter().enumerate() {
        let command = child_command(value);
        if index == 0 {
            // A cooperative policy needs a cooperative claim on protocol 1.20.
            let mut cooperative = command.clone();
            cooperative["cancellation_policy"] = json!("try_cancel");
            let refused = finish_task(&app_a, &parent_task, json!([cooperative])).await;
            assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
            assert_eq!(refused.1["reason"], "child_cancellation_policy_not_supported");
            // Retry and timeout options are served (`child_retries`).
            for (field, option) in [
                ("queue", json!("")),
                ("parallel_group_path", json!([])),
            ] {
                let mut unsupported = command.clone();
                unsupported[field] = option;
                assert_eq!(
                    finish_task(&app_a, &parent_task, json!([unsupported]))
                        .await
                        .0,
                    StatusCode::UNPROCESSABLE_ENTITY
                );
                assert_eq!(
                    run_history(&app_a, &parent["workflow_id"], &parent["run_id"])
                        .await
                        .as_array()
                        .unwrap()
                        .len(),
                    2
                );
                assert!(poll(&app_b, "child-worker", "workflow").await.is_null());
            }
        }
        let commands = json!([command]);
        let applied = finish_task(&app_a, &parent_task, commands.clone()).await;
        assert_eq!(applied.0, StatusCode::OK, "{}", applied.1);
        assert_eq!(applied.1["run_id"], parent["run_id"]);
        assert_eq!(
            finish_task(&app_b, &parent_task, commands).await.1["recorded"],
            false
        );
        assert_eq!(
            finish_task(&app_b, &parent_task, json!([child_command(7)]))
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert!(poll(&app_a, "parent-worker", "workflow").await.is_null());
        let child = poll(&app_b, "child-worker", "workflow").await;
        assert_eq!(child["workflow_type"], "child");
        assert_eq!(
            child["arguments"],
            envelope(Payload::Array(vec![Payload::Long(value)]))
        );
        assert_eq!(child["history_events"].as_array().unwrap().len(), 1);
        let history = run_history(&app_a, &parent["workflow_id"], &parent["run_id"]).await;
        let scheduled = &history[2 + index * 3]["payload"];
        let started = &child["history_events"][0]["payload"];
        assert_eq!(
            started["parent_workflow_instance_id"],
            parent["workflow_id"]
        );
        assert_eq!(started["parent_workflow_run_id"], parent["run_id"]);
        assert_eq!(started["parent_sequence"], index + 1);
        assert_eq!(started["workflow_link_id"], scheduled["child_call_id"]);
        assert_eq!(started["child_call_id"], scheduled["workflow_link_id"]);
        assert_eq!(started["declared_signals"], json!(["finish"]));
        let described = request(
            &app_a,
            "GET",
            &format!(
                "/api/workflows/{}/runs/{}",
                child["workflow_id"].as_str().unwrap(),
                child["run_id"].as_str().unwrap()
            ),
            Value::Null,
        )
        .await;
        assert_eq!(described.0, StatusCode::OK, "{}", described.1);
        for field in [
            "execution_timeout_seconds",
            "run_timeout_seconds",
            "execution_deadline_at",
            "run_deadline_at",
        ] {
            assert!(described.1[field].is_null());
        }
        let complete =
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(value))}]);
        let applied = finish_task(&app_b, &child, complete.clone()).await;
        assert_eq!(applied.0, StatusCode::OK, "{}", applied.1);
        assert_eq!(applied.1["run_id"], child["run_id"]);
        assert_eq!(
            finish_task(&app_a, &child, complete.clone()).await.1["recorded"],
            false
        );
        let (first, second) = tokio::join!(
            poll(&app_a, "parent-worker", "workflow"),
            poll(&app_b, "parent-worker", "workflow")
        );
        assert_ne!(
            first.is_null(),
            second.is_null(),
            "one durable parent resume claim"
        );
        parent_task = if first.is_null() { second } else { first };
        assert_eq!(parent_task["run_id"], parent["run_id"]);
        assert_eq!(parent_task["child_workflow_run_id"], child["run_id"]);
        assert_eq!(parent_task["child_call_id"], scheduled["child_call_id"]);
        assert_eq!(
            parent_task["open_wait_id"],
            format!("child:{}", scheduled["child_call_id"].as_str().unwrap())
        );
        assert_eq!(parent_task["resume_source_kind"], "child_workflow_run");
        assert_eq!(parent_task["resume_source_id"], child["run_id"]);
        assert_eq!(parent_task["workflow_wait_kind"], "child");
        assert_eq!(parent_task["workflow_sequence"], index + 1);
        assert_eq!(parent_task["workflow_event_type"], "ChildRunCompleted");
        let resolved = &parent_task["history_events"][4 + index * 3]["payload"];
        assert_eq!(resolved["output"], envelope(Payload::Long(value)));
        assert_eq!(resolved["result"], resolved["output"]);
        assert_eq!(resolved["child_workflow_run_id"], child["run_id"]);
        original_children.push((child, complete));
    }
    assert_ne!(
        original_children[0].0["run_id"],
        original_children[1].0["run_id"]
    );
    assert_eq!(finish_task(&app_a,&parent_task,json!([{"type":"complete_workflow","result":envelope(Payload::Array(vec![Payload::Long(9007199254740993),Payload::Long(42)]))}])).await.0,StatusCode::OK);
    let final_history = run_history(&app_b, &parent["workflow_id"], &parent["run_id"]).await;
    assert_eq!(final_history.as_array().unwrap().len(), 9);
    assert_eq!(final_history[8]["event_type"], "WorkflowCompleted");
    for (child, commands) in original_children {
        assert_eq!(
            finish_task(&app_b, &child, commands).await.1["recorded"],
            false
        );
        assert_eq!(
            finish_task(
                &app_b,
                &child,
                json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            run_history(&app_a, &child["workflow_id"], &child["run_id"])
                .await
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
    assert_eq!(
        run_history(&app_a, &parent["workflow_id"], &parent["run_id"]).await,
        final_history
    );
    assert!(poll(&app_b, "parent-worker", "workflow").await.is_null());
    node_a.close().await;
    node_b.close().await;
    database.remove().await;
}

#[tokio::test]
async fn child_lease_expiry_and_fresh_pool_recovery_preserve_original_parent_resolution() {
    if !server_windows("child_lease_expiry_and_fresh_pool_recovery_preserve_original_parent_resolution") {
        return;
    }
    let started_at = std::time::Instant::now();
    let database = TestDatabase::new().await;
    let old_node = database.open().await.unwrap();
    let database_setup = started_at.elapsed();
    let old_app = router(old_node.clone());
    register(&old_app, "worker", json!(["echo", "child"]), json!([])).await;
    let parent = start(&old_app, "child-recovery").await;
    let parent_task = poll(&old_app, "worker", "workflow").await;
    assert_eq!(
        finish_task(
            &old_app,
            &parent_task,
            json!([child_command(9007199254740993)])
        )
        .await
        .0,
        StatusCode::OK
    );
    let old = poll(&old_app, "worker", "workflow").await;
    let commands =
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]);
    old_node.close().await;
    drop(old_app);
    let reopen_started_at = std::time::Instant::now();
    let replacement = database.open().await.unwrap();
    let database_reopen = reopen_started_at.elapsed();
    let app = router(replacement.clone());
    register(&app, "replacement", json!(["echo", "child"]), json!([])).await;
    assert!(poll(&app, "replacement", "workflow").await.is_null());
    let lease =
        chrono::DateTime::parse_from_rfc3339(old["lease_expires_at"].as_str().unwrap()).unwrap();
    let delay = (lease.with_timezone(&chrono::Utc) - chrono::Utc::now())
        .to_std()
        .unwrap_or_default()
        + std::time::Duration::from_millis(100);
    let wait_started_at = std::time::Instant::now();
    tokio::time::sleep(delay).await;
    let lease_wait = wait_started_at.elapsed();
    // The lease outlasts the 30-second stale window; a registration that has
    // not heartbeated since cannot poll (`WorkerPollFence::isFresh`).
    let (status, body) = request(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"replacement"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        finish_task(&app, &old, commands.clone()).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        run_history(&app, &parent["workflow_id"], &parent["run_id"])
            .await
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        run_history(&app, &old["workflow_id"], &old["run_id"])
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let recovered = poll(&app, "replacement", "workflow").await;
    assert_eq!(recovered["task_id"], old["task_id"]);
    assert_eq!(recovered["run_id"], old["run_id"]);
    assert_eq!(recovered["workflow_task_attempt"], 2);
    assert_eq!(
        finish_task(&app, &old, commands.clone()).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        finish_task(&app, &recovered, commands.clone()).await.0,
        StatusCode::OK
    );
    let parent_resume = poll(&app, "replacement", "workflow").await;
    assert_eq!(parent_resume["run_id"], parent["run_id"]);
    assert_eq!(parent_resume["child_workflow_run_id"], old["run_id"]);
    assert_eq!(
        parent_resume["history_events"][4]["payload"]["output"],
        envelope(Payload::Long(9007199254740993))
    );
    assert_eq!(
        finish_task(&app, &recovered, commands).await.1["recorded"],
        false
    );
    assert_eq!(
        finish_task(
            &app,
            &parent_resume,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        run_history(&app, &parent["workflow_id"], &parent["run_id"])
            .await
            .as_array()
            .unwrap()
            .len(),
        6
    );
    let teardown_started_at = std::time::Instant::now();
    replacement.close().await;
    database.remove().await;
    println!(
        "execution control timing child lease recovery: database_setup_ms={} database_reopen_ms={} lease_wait_ms={} teardown_ms={} total_ms={}",
        database_setup.as_millis(),
        database_reopen.as_millis(),
        lease_wait.as_millis(),
        teardown_started_at.elapsed().as_millis(),
        started_at.elapsed().as_millis(),
    );
}

#[tokio::test]
async fn mismatched_child_call_rolls_back_child_terminal_history_and_parent_resume() {
    for corruption in [
        "UPDATE workflow_child_calls SET resolved_child_run_id='stale-child-run'",
        "DELETE FROM workflow_links",
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(&app, "worker", json!(["echo", "child"]), json!([])).await;
        let parent = start(&app, "child-mismatch").await;
        let parent_task = poll(&app, "worker", "workflow").await;
        assert_eq!(
            finish_task(&app, &parent_task, json!([child_command(7)]))
                .await
                .0,
            StatusCode::OK
        );
        let child = poll(&app, "worker", "workflow").await;
        database.execute(corruption).await;
        let result = finish_task(
            &app,
            &child,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]),
        )
        .await;
        assert_eq!(result.0, StatusCode::CONFLICT);
        assert_eq!(result.1["reason"], "child_call_mismatch");
        assert_eq!(
            run_history(&app, &child["workflow_id"], &child["run_id"])
                .await
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            run_history(&app, &parent["workflow_id"], &parent["run_id"])
                .await
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert!(poll(&app, "worker", "workflow").await.is_null());
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn direct_child_cancellation_or_termination_preserves_original_failure_and_one_parent_resumption() {
    // Workflow 2.9.0: a cancelled child resolves its parent with
    // ChildRunCancelled, a terminated one with ChildRunTerminated.
    for (pending_timer, terminate) in [(false, false), (true, false), (false, true), (true, true)] {
        let (verb, requested, closed, resolved, label) = if terminate {
            ("terminate", "TerminateRequested", "WorkflowTerminated", "ChildRunTerminated", "termination")
        } else {
            // A child that no worker has taken closes at once. The other one is asked.
            let requested = if pending_timer { "CooperativeCancellationRequested" } else { "CancelRequested" };
            ("cancel", requested, "WorkflowCancelled", "ChildRunCancelled", "cancellation")
        };
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(&app, "parent-worker", json!(["echo"]), json!([])).await;
        register(&app, "child-worker", json!(["child"]), json!([])).await;
        let parent = start(&app, "cancel-child-parent").await;
        let task = poll(&app, "parent-worker", "workflow").await;
        assert_eq!(
            finish_task(&app, &task, json!([child_command(9007199254740993_i64)]))
                .await
                .0,
            StatusCode::OK
        );
        let parent_before = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        let original = parent_before[3]["payload"].clone();
        let child_id = original["child_workflow_instance_id"].clone();
        let child_run = original["child_workflow_run_id"].clone();
        let described = request(
            &app,
            "GET",
            &format!(
                "/api/workflows/{}/runs/{}",
                child_id.as_str().unwrap(),
                child_run.as_str().unwrap()
            ),
            Value::Null,
        )
        .await;
        assert_eq!(described.0, StatusCode::OK);
        assert_eq!(
            described.1["status"], "pending",
            "unclaimed child retains published pending state"
        );
        let child_task = if pending_timer {
            let task = poll(&app, "child-worker", "workflow").await;
            assert_eq!(task["run_id"], child_run);
            assert_eq!(
                finish_task(
                    &app,
                    &task,
                    json!([{"type":"start_timer","delay_seconds":60}])
                )
                .await
                .0,
                StatusCode::OK
            );
            Some(task)
        } else {
            None
        };
        let path = format!(
            "/api/workflows/{}/runs/{}/{verb}",
            child_id.as_str().unwrap(),
            child_run.as_str().unwrap()
        );
        let asked = pending_timer && !terminate;
        let accepted = request(
            &app,
            "POST",
            &path,
            json!({"reason":format!("direct child {label} λ")}),
        )
        .await;
        assert_eq!(accepted.0, if asked { StatusCode::ACCEPTED } else { StatusCode::OK }, "{}", accepted.1);
        if asked {
            end_cleanup_time(&app, &database, &accepted.1).await;
        }
        let child_history = run_history(&app, &child_id, &child_run).await;
        assert_eq!(
            child_history
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["event_type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            if pending_timer {
                vec!["WorkflowStarted", "TimerScheduled", requested, "TimerCancelled", closed]
            } else {
                vec!["WorkflowStarted", requested, closed]
            }
        );
        let terminal = child_history.as_array().unwrap().last().unwrap();
        let failure = terminal["payload"]["failure_id"].as_str().unwrap();
        assert_eq!(
            database
                .terminal_failure_count(
                    child_run.as_str().unwrap(),
                    failure,
                    if terminate { "terminated" } else { "cancelled" },
                )
                .await,
            1
        );
        assert_eq!(
            database.cancellation_failure_message(failure).await,
            if terminate {
                "Workflow terminated: direct child termination λ"
            } else if asked {
                "Workflow cancelled: direct child cancellation λ (The time for the cleanup was over.)"
            } else {
                "Workflow cancelled: direct child cancellation λ"
            }
        );
        let parent_after = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        assert_eq!(parent_after.as_array().unwrap().len(), 5);
        let resolution = &parent_after[4];
        assert_eq!(resolution["event_type"], resolved);
        assert_eq!(resolution["payload"]["child_status"], if terminate { "terminated" } else { "cancelled" });
        assert_eq!(resolution["payload"]["failure_category"], if terminate { "terminated" } else { "cancelled" });
        if terminate {
            // `ChildRunHistory::waitSnapshotForSequence`: the wait ends as
            // cancelled, from a terminated child; the call is terminated.
            assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_waits WHERE kind='child' AND status='cancelled' AND source_status='terminated' AND summary LIKE '% terminated.'").await, 1);
            assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_child_calls WHERE status='terminated' AND closed_reason='terminated'").await, 1);
        }
        for field in [
            "child_call_id",
            "workflow_link_id",
            "child_workflow_instance_id",
            "child_workflow_run_id",
            "child_workflow_type",
            "child_run_number",
        ] {
            assert_eq!(resolution["payload"][field], original[field]);
        }
        assert_eq!(resolution["payload"]["failure_id"], failure);
        assert_eq!(
            resolution["payload"]["message"],
            terminal["payload"]["message"]
        );
        runtime.close().await;
        let fresh = database.open().await.unwrap();
        let fresh_app = router(fresh.clone());
        let duplicate = request(
            &fresh_app,
            "POST",
            &path,
            json!({"reason":"replacement reason"}),
        )
        .await;
        if asked {
            assert_eq!((duplicate.0, &duplicate.1["duplicate"]), (StatusCode::OK, &json!(true)), "{}", duplicate.1);
            assert_eq!(duplicate.1["cancellation_request"]["request_id"], accepted.1["cancellation_request"]["request_id"]);
        } else {
            assert_eq!((duplicate.0, &duplicate.1["reason"]), (StatusCode::CONFLICT, &json!("run_not_active")), "{}", duplicate.1);
        }
        assert_eq!(
            run_history(&fresh_app, &child_id, &child_run).await,
            child_history
        );
        assert_eq!(
            run_history(&fresh_app, &parent["workflow_id"], &parent["run_id"]).await,
            parent_after
        );
        if let Some(task) = child_task {
            assert_eq!(
                finish_task(
                    &fresh_app,
                    &task,
                    json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])
                )
                .await
                .0,
                StatusCode::CONFLICT
            );
        }
        assert!(poll(&fresh_app, "child-worker", "workflow").await.is_null());
        let resumed = poll(&fresh_app, "parent-worker", "workflow").await;
        assert_eq!(resumed["run_id"], parent["run_id"]);
        assert_eq!(resumed["child_workflow_run_id"], child_run);
        assert_eq!(resumed["workflow_event_type"], resolved);
        let complete = json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993_i64))}]);
        assert_eq!(
            finish_task(&fresh_app, &resumed, complete.clone()).await.0,
            StatusCode::OK
        );
        assert_eq!(
            finish_task(&fresh_app, &resumed, complete).await.1["recorded"],
            false
        );
        let final_history =
            run_history(&fresh_app, &parent["workflow_id"], &parent["run_id"]).await;
        assert_eq!(final_history.as_array().unwrap().len(), 6);
        assert_eq!(final_history[5]["event_type"], "WorkflowCompleted");
        assert!(
            poll(&fresh_app, "parent-worker", "workflow")
                .await
                .is_null()
        );
        assert_eq!(
            database
                .terminal_failure_count(
                    child_run.as_str().unwrap(),
                    failure,
                    if terminate { "terminated" } else { "cancelled" },
                )
                .await,
            1
        );
        assert_eq!(
            database.cancellation_failure_message(failure).await,
            terminal["payload"]["message"]
        );
        fresh.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn mismatched_child_cancellation_rolls_back_original_child_and_parent() {
    for corruption in [
        "UPDATE workflow_child_calls SET resolved_child_run_id='stale-child-run'",
        "DELETE FROM workflow_links",
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(&app, "worker", json!(["echo", "child"]), json!([])).await;
        let parent = start(&app, "cancel-child-mismatch").await;
        let task = poll(&app, "worker", "workflow").await;
        assert_eq!(
            finish_task(&app, &task, json!([child_command(7)])).await.0,
            StatusCode::OK
        );
        let parent_before = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        let child = parent_before[3]["payload"].clone();
        let id = &child["child_workflow_instance_id"];
        let run = &child["child_workflow_run_id"];
        let child_before = run_history(&app, id, run).await;
        database.execute(corruption).await;
        let path = format!(
            "/api/workflows/{}/runs/{}/cancel",
            id.as_str().unwrap(),
            run.as_str().unwrap()
        );
        let result = request(&app, "POST", &path, json!({"reason":"must roll back"})).await;
        assert_eq!(result.0, StatusCode::CONFLICT, "{}", result.1);
        assert_eq!(result.1["reason"], "child_call_mismatch");
        assert_eq!(run_history(&app, id, run).await, child_before);
        assert_eq!(
            run_history(&app, &parent["workflow_id"], &parent["run_id"]).await,
            parent_before
        );
        runtime.close().await;
        database.remove().await;
    }
}

async fn update_worker(app: &Router, worker: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["workflow_updates"],"workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":[{"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[{"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}]
        }}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["server_capabilities"].clone()
}

async fn open_update_wait(app: &Router, worker: &str) {
    let task = poll(app, worker, "workflow").await;
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let result = request(
        app,
        "POST",
        &path,
        completion(
            &task,
            json!([{"type":"open_signal_wait","signal_name":"finish"}]),
        ),
    )
    .await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
}

#[tokio::test]
async fn updates_preserve_original_receipts_and_fence_recovered_tasks_across_pools() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let second = database.open().await.unwrap();
    let a = router(first.clone());
    let b = router(second.clone());
    let discovery = request(&a, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(discovery.0, StatusCode::OK);
    assert_eq!(
        discovery.1["control_plane"]["request_contract"]["operations"]["update"]["fields"]["wait_for"]
            ["canonical_values"],
        json!(["accepted", "completed"]),
        "ordinary published clients discover the implemented update wait stages"
    );
    let capabilities = update_worker(&a, "update-a").await;
    assert_eq!(
        capabilities,
        discovery.1["worker_protocol"]["server_capabilities"]
    );
    let complete_command = capabilities["supported_workflow_task_commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command.as_str() == Some("complete_update"))
        .expect("worker discovery must permit the accepted update's completion");
    update_worker(&b, "update-b").await;
    let started = start(&a, "durable-update").await;
    let path = format!(
        "/api/workflows/durable-update/runs/{}/update/set",
        started["run_id"].as_str().unwrap()
    );
    let history_path = format!(
        "/api/workflows/durable-update/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)])),
        "request_id":"original-update","wait_for":"accepted"});
    open_update_wait(&a, "update-a").await;
    for (test_path, body, reason) in [
        // Without the later request id: a rejection keeps its request's receipt.
        (
            path.replace("/update/set", "/update/unknown"),
            json!({"input":input["input"]}),
            "unknown_update",
        ),
        (
            path.clone(),
            json!({"input":envelope(Payload::Array(vec![Payload::String("wrong".into())]))}),
            "invalid_update_arguments",
        ),
        // PHP refuses an undecodable blob as validation of `input.blob`.
        (
            path.clone(),
            json!({"input":{"codec":"avro","blob":"bad"}}),
            "validation_failed",
        ),
        (
            path.clone(),
            json!({"input":input["input"],"wait_for":"other"}),
            "validation_failed",
        ),
        (
            path.clone(),
            json!({"input":input["input"],"wait_timeout_seconds":0}),
            "validation_failed",
        ),
    ] {
        assert_eq!(
            request_refused(&a, "POST", &test_path, body, "refused update request").await.1["reason"],
            reason
        );
    }
    let admitted = request(&a, "POST", &path, input.clone()).await;
    assert_eq!(admitted.0, StatusCode::ACCEPTED, "{}", admitted.1);
    let before = request(&a, "GET", &history_path, Value::Null).await.1;
    // Server #934: changed arguments under the same request id are refused
    // unwritten; the same arguments return the original receipt.
    let mut changed = input.clone();
    changed["input"] = envelope(Payload::Array(vec![Payload::String(
        "must not overwrite original arguments".into(),
    )]));
    let conflict = request(&b, "POST", &path, changed).await;
    assert_eq!((conflict.0, conflict.1["reason"].clone()), (StatusCode::CONFLICT, json!("request_id_conflict")), "{}", conflict.1);
    let mut duplicate = input.clone();
    let repeated = request(&b, "POST", &path, duplicate.clone()).await;
    assert_eq!(repeated.0, StatusCode::ACCEPTED, "{}", repeated.1);
    assert_eq!(repeated.1["update_id"], admitted.1["update_id"]);
    assert_eq!(repeated.1["command_id"], admitted.1["command_id"]);
    assert_eq!(
        request(&b, "GET", &history_path, Value::Null).await.1,
        before
    );
    register(&b, "without-update-handler", json!(["echo"]), json!([])).await;
    assert!(
        poll(&b, "without-update-handler", "workflow")
            .await
            .is_null()
    );
    let polled = request(
        &a,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"update-a","task_queue":"test","timeout_seconds":0}),
    )
    .await;
    assert_eq!(polled.0, StatusCode::OK);
    assert_eq!(polled.1["server_capabilities"], capabilities);
    let old = polled.1["task"].clone();
    assert_eq!(applied_update(&old), admitted.1["update_id"]);
    // The unknown update and the invalid arguments above were recorded as
    // `UpdateRejected` events, as in PHP.
    let events = old["history_events"].as_array().unwrap();
    assert_eq!(events.len(), 8);
    assert_eq!(
        events.iter().filter(|event| event["event_type"] == "UpdateRejected").count(),
        2
    );
    let before = request(&a, "GET", &history_path, Value::Null).await.1;
    let complete_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        old["task_id"].as_str().unwrap()
    );
    let commands = json!([{"type":complete_command,"update_id":admitted.1["update_id"],"result":envelope(Payload::Long(9007199254740993))}]);
    let original = completion(&old, commands.clone());
    for (field, value) in [
        ("lease_owner", json!("wrong")),
        ("workflow_task_attempt", json!(99)),
    ] {
        let mut wrong = original.clone();
        wrong[field] = value;
        assert_eq!(
            request(&b, "POST", &complete_path, wrong).await.0,
            StatusCode::CONFLICT
        );
    }
    // Only an applied update can be answered.
    let mut wrong_update = original.clone();
    wrong_update["commands"][0]["update_id"] = json!("another-update");
    let refused = request(&a, "POST", &complete_path, wrong_update).await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(refused.1["reason"], "invalid_commands", "{}", refused.1);
    assert_eq!(refused.1["recorded"], false, "{}", refused.1);
    // Published PHP refuses an undecodable result before it applies the
    // update, naming the field.
    let mut malformed = original.clone();
    malformed["commands"][0]["result"]["blob"] = json!("not-avro");
    let refused = request(&a, "POST", &complete_path, malformed).await.1;
    assert_eq!(refused["reason"], "validation_failed", "{refused}");
    assert!(refused["errors"]["commands.0.result.blob"].is_array(), "{refused}");
    assert_eq!(
        request(&a, "GET", &history_path, Value::Null).await.1,
        before
    );
    database.set_time(false, "2000-01-01T00:00:00Z").await;
    assert_eq!(
        request(&a, "POST", &complete_path, original.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    let recovered = poll(&b, "update-b", "workflow").await;
    assert_eq!(recovered["task_id"], old["task_id"]);
    assert_eq!(applied_update(&recovered), applied_update(&old));
    assert_eq!(recovered["workflow_task_attempt"], 2);
    assert_eq!(recovered["history_events"], old["history_events"]);
    let released = completion(&recovered, commands.clone());
    // Re-registration releases the old process's original update task too.
    register(&b, "update-b", json!(["echo"]), json!([])).await;
    assert_eq!(
        request(&b, "POST", &complete_path, released.clone())
            .await
            .1["reason"],
        "task_not_leased"
    );
    assert!(
        poll(&b, "update-b", "workflow").await.is_null(),
        "a replacement without the update handler cannot reclaim it"
    );
    assert_eq!(
        request(&b, "GET", &history_path, Value::Null).await.1,
        before
    );
    update_worker(&b, "update-b").await;
    let replacement = poll(&b, "update-b", "workflow").await;
    assert_eq!(replacement["task_id"], old["task_id"]);
    assert_eq!(applied_update(&replacement), applied_update(&old));
    assert_eq!(replacement["workflow_task_attempt"], 3);
    assert_eq!(replacement["history_events"], old["history_events"]);
    assert_eq!(
        request(&b, "POST", &complete_path, released).await.1["reason"],
        "workflow_task_attempt_mismatch"
    );
    assert_eq!(
        request(&b, "GET", &history_path, Value::Null).await.1,
        before
    );
    let current = completion(&replacement, commands);
    duplicate["wait_for"] = json!("completed");
    duplicate["wait_timeout_seconds"] = json!(5);
    let waiting = {
        let app = a.clone();
        let path = path.clone();
        let body = duplicate.clone();
        tokio::spawn(async move { request(&app, "POST", &path, body).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        !waiting.is_finished(),
        "completion client is waiting on the original accepted update"
    );
    let completed = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        request(&b, "POST", &complete_path, current.clone()),
    )
    .await
    .expect("waiting update must release its database pool");
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    let receipt = waiting.await.unwrap();
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
    assert_eq!(
        receipt.1["result_envelope"],
        envelope(Payload::Long(9007199254740993))
    );
    assert_eq!(receipt.1["update_id"], admitted.1["update_id"]);
    assert_eq!(receipt.1["workflow_sequence"], 2);
    assert_eq!(
        request(&b, "POST", &complete_path, current).await.1["recorded"],
        false
    );
    assert_eq!(
        request(&a, "POST", &complete_path, original).await.0,
        StatusCode::CONFLICT
    );
    let completed_history = request(&a, "GET", &history_path, Value::Null).await.1;
    assert_eq!(
        completed_history["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["event_type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "StartAccepted",
            "WorkflowStarted",
            "SignalWaitOpened",
            "UpdateRejected",
            "UpdateRejected",
            "UpdateAccepted",
            "UpdateApplied",
            "MessageCursorAdvanced",
            "UpdateCompleted"
        ]
    );
    assert_eq!(
        completed_history["events"][5]["payload"]["update_id"],
        admitted.1["update_id"]
    );
    assert_eq!(
        completed_history["events"][8]["payload"]["result"],
        envelope(Payload::Long(9007199254740993))
    );
    assert_eq!(
        request(&a, "GET", "/api/workflows/durable-update", Value::Null)
            .await
            .1["status"],
        "waiting"
    );
    assert_eq!(
        request(
            &b,
            "POST",
            "/api/workflows/durable-update/signal/finish",
            json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    let finish = poll(&b, "update-b", "workflow").await;
    assert!(applied_update(&finish).is_null());
    let finish_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        finish["task_id"].as_str().unwrap()
    );
    assert_eq!(request(&b, "POST", &finish_path, completion(&finish,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]))).await.0, StatusCode::OK);
    first.close().await;
    second.close().await;
    let reopened = database.open().await.unwrap();
    let app = router(reopened.clone());
    assert_eq!(
        request(&app, "POST", &path, duplicate).await.1["result_envelope"],
        envelope(Payload::Long(9007199254740993))
    );
    assert_eq!(
        request(&app, "GET", "/api/workflows/durable-update", Value::Null)
            .await
            .1["status"],
        "completed"
    );
    reopened.close().await;
    database.remove().await;
}

#[tokio::test]
async fn failed_updates_preserve_terminal_identity_and_parent_continuation_after_reopen() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let second = database.open().await.unwrap();
    let a = router(first.clone());
    let b = router(second.clone());
    let capabilities = update_worker(&a, "failure-author").await;
    let discovery = request(&b, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(discovery.0, StatusCode::OK);
    assert_eq!(
        capabilities,
        discovery.1["worker_protocol"]["server_capabilities"]
    );
    let fail_command = capabilities["supported_workflow_task_commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command.as_str() == Some("fail_update"))
        .expect("worker discovery must permit the accepted update's failure");
    let started = start(&a, "failed-update-parent").await;
    open_update_wait(&a, "failure-author").await;
    let path = "/api/workflows/failed-update-parent/update/set";
    let history_path = format!(
        "/api/workflows/failed-update-parent/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)])),
        "request_id":"failed-original","wait_for":"accepted"});
    let admitted = request(&a, "POST", path, input.clone()).await;
    assert_eq!(admitted.0, StatusCode::ACCEPTED);
    let before = request(&a, "GET", &history_path, Value::Null).await.1;
    // Server #934: changed arguments under the request id conflict; the same
    // arguments return the original receipt.
    let mut changed = input.clone();
    changed["input"] = envelope(Payload::Array(vec![Payload::String(
        "changed duplicate".into(),
    )]));
    assert_eq!(request(&b, "POST", path, changed).await.1["reason"], "request_id_conflict");
    let mut duplicate = input.clone();
    assert_eq!(
        request(&b, "POST", path, duplicate.clone()).await.1["update_id"],
        admitted.1["update_id"]
    );
    assert_eq!(
        request(&b, "GET", &history_path, Value::Null).await.1,
        before
    );
    let task = poll(&a, "failure-author", "workflow").await;
    let before = request(&a, "GET", &history_path, Value::Null).await.1;
    let task_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let failed = completion(
        &task,
        json!([{"type":fail_command,"update_id":admitted.1["update_id"],
        "message":"original failure λ","exception_type":"ValueError","exception_class":"builtins.ValueError","non_retryable":true,
        "result":"ignored by PHP failure normalization","extra":{"ignored":true}}]),
    );
    for (field, value) in [
        ("message", Value::Null),
        ("message", json!(" \t")),
        ("update_id", json!("foreign")),
        ("message", json!([])),
    ] {
        let mut wrong = failed.clone();
        wrong["commands"][0][field] = value;
        assert!(!request(&b, "POST", &task_path, wrong).await.0.is_success());
        assert_eq!(
            request(&b, "GET", &history_path, Value::Null).await.1,
            before
        );
    }
    let mut stale = failed.clone();
    stale["workflow_task_attempt"] = json!(99);
    assert_eq!(
        request(&b, "POST", &task_path, stale).await.0,
        StatusCode::CONFLICT
    );
    duplicate["wait_for"] = json!("completed");
    duplicate["wait_timeout_seconds"] = json!(5);
    let waiting = {
        let app = b.clone();
        let body = duplicate.clone();
        tokio::spawn(async move { request(&app, "POST", path, body).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        !waiting.is_finished(),
        "failed result is not invented before its original author completes"
    );
    let failed_ack = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        request(&a, "POST", &task_path, failed.clone()),
    )
    .await
    .unwrap();
    assert_eq!(failed_ack.0, StatusCode::OK, "{}", failed_ack.1);
    let receipt = waiting.await.unwrap();
    assert_eq!(receipt.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", receipt.1);
    assert_eq!(receipt.1["update_status"], "failed");
    assert_eq!(receipt.1["outcome"], "update_failed");
    assert_eq!(receipt.1["reason"], Value::Null);
    assert_eq!(receipt.1["command_status"], "accepted");
    assert_eq!(receipt.1["workflow_sequence"], 2);
    assert_eq!(receipt.1["failure_message"], "original failure λ");
    assert_eq!(receipt.1["result_envelope"], Value::Null);
    for key in [
        "workflow_id",
        "run_id",
        "command_id",
        "command_status",
        "update_id",
        "update_status",
        "outcome",
        "reason",
    ] {
        assert_eq!(receipt.1["control_plane"][key], receipt.1[key]);
    }
    let failure_id = receipt.1["failure_id"].as_str().unwrap();
    assert_eq!(
        database
            .update_failure_count(admitted.1["command_id"].as_str().unwrap(), failure_id)
            .await,
        1
    );
    let completed_history = request(&a, "GET", &history_path, Value::Null).await.1;
    assert_eq!(
        completed_history["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["event_type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "StartAccepted",
            "WorkflowStarted",
            "SignalWaitOpened",
            "UpdateAccepted",
            "UpdateApplied",
            "MessageCursorAdvanced",
            "UpdateCompleted"
        ]
    );
    let failure_event = &completed_history["events"][6]["payload"];
    assert_eq!(failure_event["failure_id"], receipt.1["failure_id"]);
    assert_eq!(failure_event["exception_class"], "builtins.ValueError");
    assert_eq!(failure_event["exception_type"], "ValueError");
    assert_eq!(failure_event["exception"]["message"], "original failure λ");
    assert_eq!(completed_history["events"][5]["payload"]["new_position"], 1);
    assert_eq!(
        request(&a, "POST", &task_path, failed.clone()).await.1["recorded"],
        false
    );
    let mut changed = failed;
    changed["commands"][0]["message"] = json!("another failure");
    assert_eq!(
        request(&b, "POST", &task_path, changed).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&b, "GET", &history_path, Value::Null).await.1,
        completed_history
    );
    first.close().await;
    second.close().await;
    let reopened = database.open().await.unwrap();
    let app = router(reopened.clone());
    let repeated = request(&app, "POST", path, duplicate.clone()).await;
    assert_eq!(repeated.0, StatusCode::UNPROCESSABLE_ENTITY);
    for key in [
        "command_id",
        "update_id",
        "failure_id",
        "failure_message",
        "accepted_at",
        "applied_at",
        "closed_at",
        "workflow_sequence",
    ] {
        assert_eq!(
            repeated.1[key], receipt.1[key],
            "original failed receipt {key}"
        );
    }
    assert_eq!(
        request(&app, "GET", &history_path, Value::Null).await.1,
        completed_history
    );
    assert_eq!(
        request(
            &app,
            "GET",
            "/api/workflows/failed-update-parent",
            Value::Null
        )
        .await
        .1["status"],
        "waiting"
    );
    update_worker(&app, "replacement-author").await;
    let mut good = input;
    good["request_id"] = json!("later-good-update");
    let admitted_good = request(&app, "POST", path, good).await;
    assert_eq!(admitted_good.0, StatusCode::ACCEPTED);
    let good_task = poll(&app, "replacement-author", "workflow").await;
    assert_eq!(good_task["history_events"].as_array().unwrap().len(), 10);
    assert_eq!(
        good_task["history_events"][6]["payload"]["failure_id"],
        receipt.1["failure_id"]
    );
    let good_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        good_task["task_id"].as_str().unwrap()
    );
    assert_eq!(request(&app, "POST", &good_path, completion(&good_task, json!([{"type":"complete_update",
        "update_id":admitted_good.1["update_id"],"result":envelope(Payload::Long(9007199254740995))}]))).await.0, StatusCode::OK);
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/workflows/failed-update-parent/signal/finish",
            json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    let final_task = poll(&app, "replacement-author", "workflow").await;
    let final_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        final_task["task_id"].as_str().unwrap()
    );
    assert_eq!(request(&app, "POST", &final_path, completion(&final_task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740995))}]))).await.0, StatusCode::OK);
    let parent = request(
        &app,
        "GET",
        "/api/workflows/failed-update-parent",
        Value::Null,
    )
    .await
    .1;
    assert_eq!(parent["status"], "completed");
    assert_eq!(parent["run_id"], started["run_id"]);
    assert_eq!(
        parent["output_envelope"],
        envelope(Payload::Long(9007199254740995))
    );
    assert_eq!(
        database
            .update_failure_count(admitted.1["command_id"].as_str().unwrap(), failure_id)
            .await,
        1
    );
    assert_eq!(
        request(&app, "POST", path, duplicate).await.1["failure_id"],
        receipt.1["failure_id"]
    );
    reopened.close().await;
    database.remove().await;
}

#[tokio::test]
async fn updates_have_no_lifetime_cap_and_preserve_accepted_work_after_wait_timeout() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "update-worker").await;
    let started = start(&app, "bounded-updates").await;
    open_update_wait(&app, "update-worker").await;
    let path = "/api/workflows/bounded-updates/update/set";
    for index in 0..64 {
        // Keep the worker active: on a loaded host the loop can outlast
        // its staleness window, and a stale lease owner's task is refused.
        let (status, beat) = request(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"update-worker"})).await;
        assert_eq!(status, StatusCode::OK, "{beat}");
        // PHP's shortest completion wait is one second; one update waits it
        // out and the rest return at acceptance.
        let mut body = json!({"input":envelope(Payload::Array(vec![Payload::Long(index)])),
            "request_id":format!("bounded:{index}"),"wait_for":"accepted"});
        if index == 0 {
            body["wait_for"] = json!("completed");
            body["wait_timeout_seconds"] = json!(1);
        }
        let receipt = request(&app, "POST", path, body).await;
        assert_eq!(receipt.0, StatusCode::ACCEPTED, "{}", receipt.1);
        assert_eq!(receipt.1["wait_timed_out"], index == 0);
        let task = poll(&app, "update-worker", "workflow").await;
        assert_eq!(applied_update(&task), receipt.1["update_id"]);
        let complete_path = format!(
            "/api/worker/workflow-tasks/{}/complete",
            task["task_id"].as_str().unwrap()
        );
        let result = request(&app, "POST", &complete_path, completion(&task, json!([{
            "type":"complete_update","update_id":receipt.1["update_id"],"result":envelope(Payload::Long(index))
        }]))).await;
        assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    }
    let history_path = format!(
        "/api/workflows/bounded-updates/runs/{}/history?page_size=1000",
        started["run_id"].as_str().unwrap()
    );
    let before = request(&app, "GET", &history_path, Value::Null).await.1;
    assert_eq!(
        before["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event_type"] == "UpdateCompleted")
            .count(),
        64
    );
    let conflict = request(&app, "POST", path, json!({
        "input":envelope(Payload::Array(vec![Payload::Long(999)])),"request_id":"bounded:0","wait_for":"completed"
    })).await;
    assert_eq!(conflict.1["reason"], "request_id_conflict", "{}", conflict.1);
    let duplicate = request(&app, "POST", path, json!({
        "input":envelope(Payload::Array(vec![Payload::Long(0)])),"request_id":"bounded:0","wait_for":"completed"
    })).await;
    assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
    assert_eq!(duplicate.1["result_envelope"], envelope(Payload::Long(0)));
    assert_eq!(
        request(&app, "GET", &history_path, Value::Null).await.1,
        before
    );
    // Published PHP bounds only pending updates (DW_V2_LIMIT_PENDING_UPDATES),
    // not how many a run receives over its life.
    let more = request(&app, "POST", path, json!({
        "input":envelope(Payload::Array(vec![Payload::Long(65)])),"wait_for":"accepted","request_id":"beyond-64"
    })).await;
    assert_eq!(more.0, StatusCode::ACCEPTED, "{}", more.1);
    assert_eq!(more.1["update_status"], "accepted", "{}", more.1);
    runtime.close().await;
    database.remove().await;
}

async fn query_worker(app: &Router, worker: &str) {
    let (status, body) = request(app,"POST","/api/worker/register",json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["query_tasks"],"workflow_command_contracts":{"echo":{
        "queries":["state"],"query_contracts":[{"name":"state","parameters":[{"name":"request","position":0,
        "type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn await_query(app: &Router, worker: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let task = poll(app, worker, "query").await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("query must be admitted without holding the database pool")
}

#[tokio::test]
async fn queries_fence_recovered_leases_across_pools_without_mutating_the_run() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let second = database.open().await.unwrap();
    let a = router(first.clone());
    let b = router(second.clone());
    query_worker(&a, "query-a").await;
    query_worker(&b, "query-b").await;
    let started = start(&a, "read-only-query").await;
    let query_path = format!(
        "/api/workflows/read-only-query/runs/{}/query/state",
        started["run_id"].as_str().unwrap()
    );
    let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))});
    // Queries during an open workflow task wait for their claim; see
    // `query_open_tasks`.
    let workflow_task = poll(&a, "query-a", "workflow").await;
    let complete_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        workflow_task["task_id"].as_str().unwrap()
    );
    assert_eq!(
        request(
            &a,
            "POST",
            &complete_path,
            completion(
                &workflow_task,
                json!([{
        "type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    let history_path = format!(
        "/api/workflows/read-only-query/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    let before = request(&a, "GET", &history_path, Value::Null).await.1;
    let run_before = request(&a, "GET", "/api/workflows/read-only-query", Value::Null)
        .await
        .1;
    for (path, input, expected) in [
        (
            query_path.replace("/query/state", "/query/unknown"),
            input.clone(),
            "rejected_unknown_query",
        ),
        (
            query_path.clone(),
            json!({"input":envelope(Payload::Array(vec![Payload::String("wrong".into())]))}),
            "invalid_query_arguments",
        ),
        (
            query_path.clone(),
            json!({"input":{"codec":"avro","blob":"bad-avro"}}),
            "invalid_query_arguments",
        ),
    ] {
        assert_eq!(
            request(&a, "POST", &path, input).await.1["reason"],
            expected
        );
    }
    let waiting = {
        let app = a.clone();
        let path = query_path.clone();
        let input = input.clone();
        tokio::spawn(async move { request(&app, "POST", &path, input).await })
    };
    let claim = await_query(&b, "query-a").await;
    assert_eq!(claim["run_status"], "completed");
    // Worker snapshots retain durable row IDs/links; the control-plane
    // history endpoint exposes its documented timestamp projection and the
    // command principal, which these unauthenticated commands do not record.
    let projected = Value::Array(
        claim["history_events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| {
                json!({"sequence":event["sequence"],"event_type":event["event_type"],
            "payload":event["payload"],"timestamp":event["recorded_at"],"principal":event_principal(&event["payload"])})
            })
            .collect(),
    );
    assert_eq!(projected, before["events"]);
    assert_eq!(claim["query_arguments"], input["input"]);
    // A later poll from the claiming worker is an independent slot. The live
    // lease stays with the original claim, as in published PHP.
    assert!(poll(&a, "query-a", "query").await.is_null());
    assert!(poll(&b, "query-b", "query").await.is_null());
    let finish_path = format!(
        "/api/worker/query-tasks/{}/complete",
        claim["query_task_id"].as_str().unwrap()
    );
    let result = envelope(Payload::Long(9007199254740993));
    let completion = json!({"lease_owner":"query-a","query_task_attempt":claim["query_task_attempt"],"result_envelope":result});
    let mut wrong = completion.clone();
    wrong["lease_owner"] = json!("query-b");
    assert_eq!(
        request(&b, "POST", &finish_path, wrong).await.1["reason"],
        "lease_owner_mismatch"
    );
    let mut invalid = completion.clone();
    invalid["result_envelope"]["blob"] = json!("not-avro");
    assert_eq!(
        request(&b, "POST", &finish_path, invalid).await.1["reason"],
        "invalid_query_result"
    );
    match &database {
        TestDatabase::Sqlite(_) => database.execute("UPDATE dw_query_cache SET value=json_set(value,'$.lease_expires_at','2000-01-01T00:00:00.000000Z') WHERE value LIKE '%\"status\":\"leased\"%'").await,
        TestDatabase::Postgres{..} => database.execute("UPDATE dw_query_cache SET value=jsonb_set(value::jsonb,'{lease_expires_at}','\"2000-01-01T00:00:00.000000Z\"')::text WHERE value LIKE '%\"status\":\"leased\"%'").await,
        TestDatabase::MySql{..} => database.execute("UPDATE dw_query_cache SET value=JSON_SET(value,'$.lease_expires_at','2000-01-01T00:00:00.000000Z') WHERE value LIKE '%\"status\":\"leased\"%'").await,
    }
    assert_eq!(
        request(&a, "POST", &finish_path, completion.clone())
            .await
            .1["reason"],
        "lease_expired"
    );
    let recovered = await_query(&a, "query-b").await;
    assert_eq!(recovered["query_task_id"], claim["query_task_id"]);
    assert_eq!(recovered["query_task_attempt"], 2);
    assert_eq!(recovered["history_events"], claim["history_events"]);
    assert_eq!(
        request(&a, "POST", &finish_path, completion.clone())
            .await
            .1["reason"],
        "lease_owner_mismatch"
    );
    let mut current = completion.clone();
    current["lease_owner"] = json!("query-b");
    assert_eq!(
        request(&b, "POST", &finish_path, current.clone()).await.1["reason"],
        "query_task_attempt_mismatch"
    );
    current["query_task_attempt"] = json!(2);
    assert_eq!(
        request(&b, "POST", &finish_path, current.clone()).await.0,
        StatusCode::OK
    );
    let outcome = waiting.await.unwrap();
    assert_eq!(outcome.0, StatusCode::OK, "{}", outcome.1);
    assert_eq!(outcome.1["result_envelope"], result);
    let duplicate = request(&b, "POST", &finish_path, current).await;
    assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
    assert_eq!(duplicate.1["recorded"], false);
    assert_eq!(
        request(&a, "GET", &history_path, Value::Null).await.1,
        before
    );
    assert_eq!(
        request(&b, "GET", "/api/workflows/read-only-query", Value::Null)
            .await
            .1,
        run_before
    );
    first.close().await;
    second.close().await;
    database.remove().await;
}

#[tokio::test]
async fn queries_bound_abandoned_requests_reclaim_expired_entries_and_deliver_worker_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "query-worker").await;
    start(&app, "bounded-queries").await;
    let task = poll(&app, "query-worker", "workflow").await;
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    assert_eq!(
        request(
            &app,
            "POST",
            &path,
            completion(
                &task,
                json!([{"type":"complete_workflow",
        "result":envelope(Payload::Long(1))}])
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))});
    // A caller that goes away frees its place, but its query stays open until
    // its deadline. All Server processes together hold 64 of them.
    for open in [16, 32, 48, 64] {
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let (app, input) = (app.clone(), input.clone());
            callers.spawn(async move { request(&app, "POST", "/api/workflows/bounded-queries/query/state", input).await });
        }
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let queue = request(&app, "GET", "/api/task-queues/test", Value::Null).await.1;
                if queue["admission"]["query_tasks"]["approximate_pending_count"] == open {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        callers.abort_all();
        while callers.join_next().await.is_some() {}
    }
    let hasty = router(runtime.clone().with_query_task_config(durable_workflow_server::runtime::QueryTaskConfig {
        timeout_seconds: 1,
        ..Default::default()
    }));
    let rejected = request(&hasty, "POST", "/api/workflows/bounded-queries/query/state", input.clone()).await;
    // PHP answers a full queue 429 with its query refusal body.
    assert_eq!(rejected.0, StatusCode::TOO_MANY_REQUESTS, "{}", rejected.1);
    assert_eq!(rejected.1["reason"], "query_task_queue_full");
    assert_eq!(
        (&rejected.1["workflow_id"], &rejected.1["query_name"], &rejected.1["target_scope"], &rejected.1["result"]),
        (&json!("bounded-queries"), &json!("state"), &json!("instance"), &Value::Null),
        "{}",
        rejected.1
    );
    assert!(rejected.1["run_id"].as_str().is_some_and(|id| !id.is_empty()), "{}", rejected.1);
    assert_eq!(
        rejected.1["message"],
        "Query task queue [test] in namespace [default] reached the configured pending limit of 64.",
        "{}",
        rejected.1
    );
    database
        .execute("UPDATE dw_query_cache SET expiration=0")
        .await;
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            request(
                &app,
                "POST",
                "/api/workflows/bounded-queries/query/state",
                input,
            )
            .await
        })
    };
    let claim = await_query(&app, "query-worker").await;
    let path = format!(
        "/api/worker/query-tasks/{}/fail",
        claim["query_task_id"].as_str().unwrap()
    );
    assert_eq!(request(&app,"POST",&path,json!({"lease_owner":"query-worker","query_task_attempt":1,
        "failure":{"reason":"query_rejected","message":"handler refused the request","type":"TestFailure"}})).await.0,StatusCode::OK);
    let result = waiting.await.unwrap();
    assert_eq!(result.0, StatusCode::CONFLICT);
    assert_eq!(result.1["reason"], "query_rejected");
    assert_eq!(result.1["message"], "handler refused the request");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn buffered_signals_survive_restart_and_each_wait_commits_once() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    let definition = json!({"worker_id":"signal-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],
        "workflow_command_contracts":{"echo":{"signals":["payload"],"signal_contracts":[{"name":"payload","parameters":[{"name":"value","position":0,"type":"array","required":true,"variadic":false,"default_available":false,"allows_null":false}]}]}}});
    assert_eq!(
        request(&app, "POST", "/api/worker/register", definition)
            .await
            .0,
        StatusCode::CREATED
    );
    let started = start(&app, "buffered-signals").await;
    let task = poll(&app, "signal-worker", "workflow").await;
    let history_path = format!(
        "/api/workflows/buffered-signals/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    let signal_path = format!(
        "/api/workflows/buffered-signals/runs/{}/signal/payload",
        started["run_id"].as_str().unwrap()
    );
    let value = Payload::Map(std::collections::BTreeMap::from([
        ("count".into(), Payload::Long(9007199254740993)),
        ("message".into(), Payload::String("signal λ".into())),
    ]));
    // Two signals with the same arguments are two commands only under two
    // request ids; one request id is one command (Server #934).
    let input = json!({"input":envelope(Payload::Array(vec![value.clone()])),"request_id":"signal-a"});
    let mut input_b = input.clone();
    input_b["request_id"] = json!("signal-b");
    let accepted_a = request(&app, "POST", &signal_path, input.clone()).await;
    let accepted_b = request(&app, "POST", &signal_path, input_b).await;
    assert_eq!(accepted_a.0, StatusCode::ACCEPTED, "{}", accepted_a.1);
    assert_eq!(accepted_b.0, StatusCode::ACCEPTED, "{}", accepted_b.1);
    assert_ne!(accepted_a.1["command_id"], accepted_b.1["command_id"]);
    assert_eq!(accepted_a.1["command_sequence"], 2);
    assert_eq!(accepted_b.1["command_sequence"], 3);
    // A leased initial task remains the only open task; accepted input waits
    // durably until completion opens a matching wait.
    assert!(poll(&app, "signal-worker", "workflow").await.is_null());
    let before = request(&app, "GET", &history_path, Value::Null).await.1;
    assert_eq!(before["events"].as_array().unwrap().len(), 4);
    let signals = [
        &before["events"][2]["payload"],
        &before["events"][3]["payload"],
    ];
    assert_ne!(signals[0]["signal_id"], signals[1]["signal_id"]);
    for (index, signal) in signals.iter().enumerate() {
        assert_eq!(signal["command"]["message_sequence"], index + 1);
        assert_eq!(signal["workflow_run_id"], started["run_id"]);
    }
    for (path, body, expected) in [
        (
            signal_path.clone(),
            json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            signal_path.clone(),
            json!({"input":{"codec":"avro","blob":"not-avro"}}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            signal_path.replace("/signal/payload", "/signal/unknown"),
            json!({"input":input["input"].clone(),"request_id":"signal-unknown"}),
            StatusCode::NOT_FOUND,
        ),
        (
            signal_path.replace(started["run_id"].as_str().unwrap(), "historical-run"),
            input,
            StatusCode::CONFLICT,
        ),
    ] {
        assert_eq!(request(&app, "POST", &path, body).await.0, expected);
        assert_eq!(
            request(&app, "GET", &history_path, Value::Null).await.1,
            before
        );
    }
    let complete_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let open = completion(
        &task,
        json!([{"type":"open_signal_wait","signal_name":"payload"},{"type":"open_signal_wait","signal_name":"payload"}]),
    );
    assert_eq!(
        request(&app, "POST", &complete_path, open.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app, "POST", &complete_path, open).await.1["recorded"],
        false
    );
    first.close().await;
    let a = database.open().await.unwrap();
    let b = database.open().await.unwrap();
    let app_a = router(a.clone());
    let app_b = router(b.clone());
    let (claim_a, claim_b) = tokio::join!(
        poll(&app_a, "signal-worker", "workflow"),
        poll(&app_b, "signal-worker", "workflow")
    );
    assert_ne!(claim_a.is_null(), claim_b.is_null());
    let resumed = if claim_a.is_null() { claim_b } else { claim_a };
    assert_eq!(resumed["run_id"], started["run_id"]);
    let resume_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        resumed["task_id"].as_str().unwrap()
    );
    let finish = completion(
        &resumed,
        json!([{"type":"complete_workflow","result":envelope(value.clone())}]),
    );
    let mut stale = finish.clone();
    stale["workflow_task_attempt"] = json!(99);
    assert_eq!(
        request(&app_b, "POST", &resume_path, stale).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app_a, "POST", &resume_path, finish.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app_b, "POST", &resume_path, finish).await.1["recorded"],
        false
    );
    let history = request(&app_a, "GET", &history_path, Value::Null).await.1;
    let events = history["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event["event_type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "StartAccepted",
            "WorkflowStarted",
            "SignalReceived",
            "SignalReceived",
            "SignalWaitOpened",
            "SignalWaitOpened",
            "SignalApplied",
            "SignalApplied",
            "MessageCursorAdvanced",
            "WorkflowCompleted"
        ]
    );
    for (index, (opened, applied)) in [(4, 6), (5, 7)].into_iter().enumerate() {
        assert_eq!(events[opened]["payload"]["sequence"], index + 1);
        assert_eq!(
            events[applied]["payload"]["signal_id"],
            signals[index]["signal_id"]
        );
        assert_eq!(
            events[applied]["payload"]["workflow_command_id"],
            signals[index]["workflow_command_id"]
        );
        assert_eq!(
            events[applied]["payload"]["signal_wait_id"],
            events[opened]["payload"]["signal_wait_id"]
        );
        assert_eq!(events[applied]["payload"]["sequence"], index + 1);
        assert_eq!(
            ValueCodec::new()
                .unwrap()
                .decode(
                    signals[index]["arguments"]["blob"]
                        .as_str()
                        .unwrap()
                )
                .unwrap(),
            Payload::Array(vec![value.clone()])
        );
    }
    assert_eq!(events[8]["payload"]["previous_position"], 0);
    assert_eq!(events[8]["payload"]["new_position"], 2);
    assert!(poll(&app_a, "signal-worker", "workflow").await.is_null());
    a.close().await;
    b.close().await;
    database.remove().await;
}

#[tokio::test]
async fn durable_timer_survives_restart_and_two_nodes_fire_once_without_polling() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "durable-timer").await;
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let task = poll(&app, "worker", "workflow").await;
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let body = completion(&task, json!([{"type":"start_timer","delay_seconds":2}]));
    let scheduled = request(&app, "POST", &path, body.clone()).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    assert_eq!(
        request(&app, "POST", &path, body).await.1["recorded"],
        false
    );
    assert!(poll(&app, "worker", "workflow").await.is_null());
    let history_path = format!(
        "/api/workflows/durable-timer/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    let before = request(&app, "GET", &history_path, Value::Null).await.1;
    assert_eq!(before["events"].as_array().unwrap().len(), 3);
    let timer = before["events"][2]["payload"].clone();
    runtime.close().await;

    let (a, b) = tokio::join!(database.open(), database.open());
    let (a, b) = (a.unwrap(), b.unwrap());
    let app_a = router(a.clone());
    let app_b = router(b.clone());
    // Timers must fire independently of a worker poll. Reopened nodes recover
    // only committed database state; no process-local timer survives close.
    let budget = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let fired = loop {
        let history = request(&app_a, "GET", &history_path, Value::Null).await.1;
        if history["events"].as_array().unwrap().len() == 4 {
            break history;
        }
        assert!(
            tokio::time::Instant::now() < budget,
            "timer did not recover: {history}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let fired_payload = &fired["events"][3]["payload"];
    assert_eq!(fired["events"][3]["event_type"], "TimerFired");
    assert_eq!(fired_payload["timer_id"], timer["timer_id"]);
    assert_eq!(fired_payload["sequence"], 1);
    assert_eq!(fired_payload["fire_at"], timer["fire_at"]);
    assert!(
        chrono::DateTime::parse_from_rfc3339(fired_payload["fired_at"].as_str().unwrap()).unwrap()
            >= chrono::DateTime::parse_from_rfc3339(timer["fire_at"].as_str().unwrap()).unwrap()
    );
    let (claim_a, claim_b) = tokio::join!(
        poll(&app_a, "worker", "workflow"),
        poll(&app_b, "worker", "workflow")
    );
    assert_ne!(claim_a.is_null(), claim_b.is_null());
    let resumed = if claim_a.is_null() { claim_b } else { claim_a };
    assert_eq!(resumed["run_id"], started["run_id"]);
    let completed = request(
        &app_a,
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/complete",
            resumed["task_id"].as_str().unwrap()
        ),
        completion(
            &resumed,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]),
        ),
    )
    .await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let history = request(&app_b, "GET", &history_path, Value::Null).await.1;
    assert_eq!(history["events"].as_array().unwrap().len(), 5);
    assert_eq!(history["events"][4]["event_type"], "WorkflowCompleted");
    a.close().await;
    b.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_task_of_tomorrow_remains_waiting() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "task-of-tomorrow").await;
    register(&app, "worker", json!(["echo"]), json!(["activity-echo"])).await;

    let tomorrow = chrono::Utc::now() + chrono::Duration::days(1);
    database.set_availability("workflow", tomorrow).await;
    assert!(poll(&app, "worker", "workflow").await.is_null());
    database.set_availability("workflow", tomorrow - chrono::Duration::days(2)).await;
    let task = poll(&app, "worker", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"]);
    assert_eq!(task["workflow_task_attempt"], 1);
    assert!(poll(&app, "worker", "workflow").await.is_null());
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let schedule = json!({"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))});
    assert_eq!(
        request(&app, "POST", &path, completion(&task, json!([schedule])))
            .await
            .0,
        StatusCode::OK
    );

    database.set_availability("activity", tomorrow).await;
    assert!(poll(&app, "worker", "activity").await.is_null());
    database.set_availability("activity", tomorrow - chrono::Duration::days(2)).await;
    let activity = poll(&app, "worker", "activity").await;
    assert_eq!(activity["run_id"], started["run_id"]);
    assert_eq!(activity["attempt_number"], 1);
    assert!(poll(&app, "worker", "activity").await.is_null());
    let path = format!(
        "/api/worker/activity-tasks/{}/complete",
        activity["task_id"].as_str().unwrap()
    );
    let result = envelope(Payload::Long(7));
    let body = json!({"lease_owner":"worker","activity_attempt_id":activity["activity_attempt_id"],"result":result});
    assert_eq!(
        request(&app, "POST", &path, body.clone()).await.1["recorded"],
        true
    );
    assert_eq!(
        request(&app, "POST", &path, body).await.1["recorded"],
        false
    );
    let resumed = poll(&app, "worker", "workflow").await;
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        resumed["task_id"].as_str().unwrap()
    );
    assert_eq!(
        request(
            &app,
            "POST",
            &path,
            completion(
                &resumed,
                json!([{"type":"complete_workflow","result":result}])
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    let types: Vec<_> = resumed["history_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "StartAccepted",
            "WorkflowStarted",
            "ActivityScheduled",
            "ActivityStarted",
            "ActivityCompleted"
        ]
    );
    let (status, described) =
        request(&app, "GET", "/api/workflows/task-of-tomorrow", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(described["status"], "completed");
    assert_eq!(described["run_id"], started["run_id"]);
    assert_eq!(described["output_envelope"], result);
    let (status, history) = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/task-of-tomorrow/runs/{}/history",
            started["run_id"].as_str().unwrap()
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["events"].as_array().unwrap().len(), 6);
    assert_eq!(history["events"][5]["event_type"], "WorkflowCompleted");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn cooperative_root_request_preserves_original_context_across_duplicates_and_fresh_pools() {
    let database = TestDatabase::new().await;
    let runtime_a = database.open().await.unwrap();
    let runtime_b = database.open().await.unwrap();
    let app_a = router(runtime_a.clone());
    let app_b = router(runtime_b.clone());
    let started = start(&app_a, "cooperative-root").await;
    picked_up(&database).await;
    let workflow = json!("cooperative-root");
    let run = started["run_id"].clone();
    let path = format!(
        "/api/workflows/cooperative-root/runs/{}/cancel",
        run.as_str().unwrap()
    );
    let prefix = run_history(&app_b, &workflow, &run).await;
    let accepted = request(
        &app_a,
        "POST",
        &path,
        json!({"reason":"cooperative cancellation λ","cleanup_timeout_seconds":30}),
    )
    .await;
    // This is the tests-first native gap: the published root request contract
    // has already executed in PHP and embedded mode. Admission alone does not
    // establish cleanup, worker protocol support or a completed workflow.
    assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
    assert_eq!(accepted.1["accepted"], true);
    assert_eq!(accepted.1["duplicate"], false);
    assert_eq!(accepted.1["run_status"], "pending");
    let pending = &accepted.1["cancellation_request"];
    assert!(
        pending["request_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(pending["delivery_sequence"], Value::Null);
    assert_eq!(pending["delivered_at"], Value::Null);
    let requested_at =
        chrono::DateTime::parse_from_rfc3339(pending["requested_at"].as_str().unwrap()).unwrap();
    let deadline =
        chrono::DateTime::parse_from_rfc3339(pending["cleanup_deadline_at"].as_str().unwrap())
            .unwrap();
    assert_eq!(
        (deadline - requested_at).num_microseconds(),
        Some(30_000_000)
    );
    let history = run_history(&app_b, &workflow, &run).await;
    let events = history.as_array().unwrap();
    assert_eq!(&events[..2], prefix.as_array().unwrap());
    assert_eq!(events.len(), 3);
    assert_eq!(events[2]["event_type"], "CooperativeCancellationRequested");
    let context = &events[2]["payload"]["cancellation"];
    assert_eq!(
        context["schema"],
        "durable-workflow.cancellation-context/v1"
    );
    assert_eq!(context["request_id"], pending["request_id"]);
    assert_eq!(context["root_request_id"], pending["request_id"]);
    assert_eq!(context["root_workflow_instance_id"], workflow);
    assert_eq!(context["root_workflow_run_id"], run);
    assert_eq!(context["parent_request_id"], Value::Null);
    assert_eq!(context["reason"], "cooperative cancellation λ");
    assert_eq!(context["requested_at"], pending["requested_at"]);
    assert_eq!(
        context["cleanup_deadline_at"],
        pending["cleanup_deadline_at"]
    );
    assert_eq!(
        context["requester"],
        json!({"type":"auth:token","id":"legacy-token","label":"Admin"})
    );
    assert_eq!(context["source"], "control_plane");
    assert_eq!(
        context["lineage"],
        json!([{"request_id":pending["request_id"],"workflow_instance_id":workflow,"workflow_run_id":run}])
    );
    for app in [&app_a, &app_b] {
        let duplicate = request(
            app,
            "POST",
            &path,
            json!({"reason":"replacement","cleanup_timeout_seconds":300}),
        )
        .await;
        assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
        assert_eq!(duplicate.1["duplicate"], true);
        assert_eq!(duplicate.1["cancellation_request"], *pending);
        assert_eq!(run_history(app, &workflow, &run).await, history);
    }
    runtime_a.close().await;
    runtime_b.close().await;
    let fresh = database.open().await.unwrap();
    let app = router(fresh.clone());
    let duplicate = request(
        &app,
        "POST",
        &path,
        json!({"reason":"fresh replacement","cleanup_timeout_seconds":3600}),
    )
    .await;
    assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
    assert_eq!(duplicate.1["cancellation_request"], *pending);
    assert_eq!(run_history(&app, &workflow, &run).await, history);
    fresh.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cancel_is_accepted_whatever_worker_holds_the_run() {
    for capabilities in [json!([]), json!(["cooperative_cancellation"])] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"owner","task_queue":"test","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":capabilities}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let started = start(&app, "immutable-claim").await;
        let (status, claimed) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"owner","task_queue":"test","timeout_seconds":0}), "1.20").await;
        assert_eq!((status, &claimed["task"]["run_id"]), (StatusCode::OK, &started["run_id"]), "{claimed}");
        let requested = request(
            &app,
            "POST",
            &format!(
                "/api/workflows/immutable-claim/runs/{}/cancel",
                started["run_id"].as_str().unwrap()
            ),
            json!({"reason":"original","cleanup_timeout_seconds":30}),
        )
        .await;
        assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
        assert_eq!(requested.1["run_status"], "pending");
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn cooperative_requested_root_requires_capable_poll() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "requested-root").await;
    picked_up(&database).await;
    let path = format!(
        "/api/workflows/requested-root/runs/{}/cancel",
        started["run_id"].as_str().unwrap()
    );
    let accepted = request(
        &app,
        "POST",
        &path,
        json!({"reason":"original","cleanup_timeout_seconds":30}),
    )
    .await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
    let registration = json!({"worker_id":"root-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":[]});
    assert_eq!(
        request(&app, "POST", "/api/worker/register", registration.clone())
            .await
            .0,
        StatusCode::CREATED
    );
    let poll_body = json!({"worker_id":"root-worker","task_queue":"test","timeout_seconds":0,"protocol_version":"1.20"});
    let incapable = request_protocol(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        poll_body.clone(),
        "1.20",
    )
    .await;
    assert_eq!(incapable.0, StatusCode::OK, "{}", incapable.1);
    assert_eq!(incapable.1["task"], Value::Null);
    let mut capable = registration;
    capable["capabilities"] = json!(["cooperative_cancellation"]);
    assert_eq!(
        request_protocol(&app, "POST", "/api/worker/register", capable, "1.20")
            .await
            .0,
        StatusCode::CREATED
    );
    let claimed = request_protocol(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        poll_body,
        "1.20",
    )
    .await;
    assert_eq!(claimed.0, StatusCode::OK, "{}", claimed.1);
    assert_eq!(claimed.1["task"]["run_id"], started["run_id"]);
    assert_eq!(claimed.1["task"]["workflow_task_attempt"], 1);
    assert_eq!(
        claimed.1["task"]["cancellation_request"],
        accepted.1["cancellation_request"]
    );
    let expires = chrono::DateTime::parse_from_rfc3339(
        claimed.1["task"]["lease_expires_at"].as_str().unwrap(),
    )
    .unwrap();
    let deadline = chrono::DateTime::parse_from_rfc3339(
        accepted.1["cancellation_request"]["cleanup_deadline_at"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(expires <= deadline);
    assert!(expires <= chrono::Utc::now() + chrono::Duration::seconds(60));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn cooperative_root_validation_and_concurrent_requests_preserve_one_original_command() {
    let database = TestDatabase::new().await;
    let a = database.open().await.unwrap();
    let b = database.open().await.unwrap();
    let app_a = router(a.clone());
    let app_b = router(b.clone());
    let started = start(&app_a, "concurrent-root").await;
    picked_up(&database).await;
    let workflow = json!("concurrent-root");
    let run = &started["run_id"];
    let path = format!(
        "/api/workflows/concurrent-root/runs/{}/cancel",
        run.as_str().unwrap()
    );
    let prefix = run_history(&app_a, &workflow, run).await;
    assert_eq!(
        request(
            &app_a,
            "POST",
            "/api/workflows/concurrent-root/runs/missing/cancel",
            json!({})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    for budget in [json!(0), json!(-1), json!(3601), json!(1.5), json!(false)] {
        assert_eq!(
            request_refused(
                &app_a,
                "POST",
                &path,
                json!({"cleanup_timeout_seconds":budget}),
                "cleanup timeout out of range",
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        request_refused(&app_a, "POST", &path, json!({"reason":"λ".repeat(1001)}), "reason too long")
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(run_history(&app_b, &workflow, run).await, prefix);
    let body = json!({"reason":" \toriginal λ\u{a0}","cleanup_timeout_seconds":30});
    let (left, right) = tokio::join!(
        request(&app_a, "POST", &path, body.clone()),
        request(&app_b, "POST", &path, body)
    );
    assert_eq!(
        [left.0, right.0]
            .iter()
            .filter(|status| **status == StatusCode::ACCEPTED)
            .count(),
        1
    );
    assert_eq!(
        [left.0, right.0]
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        left.1["cancellation_request"],
        right.1["cancellation_request"]
    );
    let history = run_history(&app_b, &workflow, run).await;
    let events = history.as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(&events[..2], prefix.as_array().unwrap());
    assert_eq!(events[2]["payload"]["cancellation"]["reason"], "original λ");
    a.close().await;
    b.close().await;
    database.remove().await;
}

/// Marks every workflow task as one that a worker had once, so that its run may
/// have something to clean up.
async fn picked_up(database: &TestDatabase) {
    database.execute("UPDATE workflow_tasks SET leased_at=created_at WHERE task_type='workflow' AND leased_at IS NULL").await;
}

/// Cancels a run that a worker has taken up, and ends its cleanup time before
/// the workflow hears of it. `path` names the workflow, or one run of it.
async fn cancel_without_cleanup(app: &Router, database: &TestDatabase, path: &str, reason: &str) -> Value {
    let (status, accepted) = request(app, "POST", &format!("{path}/cancel"), json!({"reason": reason})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    end_cleanup_time(app, database, &accepted).await;
    accepted
}

/// Ends the cleanup time of an accepted cancel and waits until its run is closed.
async fn end_cleanup_time(app: &Router, database: &TestDatabase, accepted: &Value) {
    let run = accepted["run_id"].as_str().unwrap();
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET cancellation_deadline_at='2000-01-01 00:00:00' WHERE id='{run}'"))).await;
    let path = format!("/api/workflows/{}/runs/{run}", accepted["workflow_id"].as_str().unwrap());
    for _ in 0..400 {
        if request(app, "GET", &path, Value::Null).await.1["status"] == "cancelled" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the cleanup time is over and {run} is still open");
}

async fn cooperative_poll(app: &Router, kind: &str) -> Value {
    let response = request_protocol(
        app,
        "POST",
        &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":"cleanup-worker","task_queue":"test","timeout_seconds":0}),
        "1.20",
    )
    .await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1["task"].clone()
}

#[tokio::test]
async fn cancellation_received_during_a_claim_resumes_after_the_ordinary_prefix_commit() {
    let database = TestDatabase::new().await;
    let original = database.open().await.unwrap();
    let app = router(original.clone());
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let started = start(&app, "claimed-prefix").await;
    let workflow = json!("claimed-prefix");
    let run = started["run_id"].clone();
    let task = cooperative_poll(&app, "workflow").await;
    assert!(!task.is_null());
    let prefix = run_history(&app, &workflow, &run).await;
    let control = format!(
        "/api/workflows/claimed-prefix/runs/{}/cancel",
        run.as_str().unwrap()
    );
    let requested = request(
        &app,
        "POST",
        &control,
        json!({"reason":"during ordinary prefix","cleanup_timeout_seconds":30}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let pending = requested.1["cancellation_request"].clone();
    // The already claimed worker can commit an ordinary prefix before seeing
    // the new control request. That commit must leave a capable resumption.
    let completed = finish_task(
        &app,
        &task,
        json!([{"type":"start_timer","delay_seconds":60}]),
    )
    .await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    let after_commit = run_history(&app, &workflow, &run).await;
    assert_eq!(
        &after_commit.as_array().unwrap()[..2],
        prefix.as_array().unwrap()
    );
    assert_eq!(
        after_commit[2]["event_type"],
        "CooperativeCancellationRequested"
    );
    assert_eq!(after_commit[3]["event_type"], "TimerScheduled");
    original.close().await;

    let fresh = database.open().await.unwrap();
    let app = router(fresh.clone());
    assert_eq!(run_history(&app, &workflow, &run).await, after_commit);
    let resumed = cooperative_poll(&app, "workflow").await;
    assert!(!resumed.is_null());
    assert_ne!(resumed["task_id"], task["task_id"]);
    assert_eq!(resumed["cancellation_request"], pending);
    let delivered = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", resumed["task_id"].as_str().unwrap()),
        json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"],
            "request_id":pending["request_id"],"sequence":1,"call_kind":"timer"}), "1.20").await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    let finished = finish_task(
        &app,
        &resumed,
        json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]),
    )
    .await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    let history = run_history(&app, &workflow, &run).await;
    let types: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "StartAccepted",
            "WorkflowStarted",
            "CooperativeCancellationRequested",
            "TimerScheduled",
            "TimerCancelled",
            "CooperativeCancellationDelivered",
            "WorkflowCancelled"
        ]
    );
    assert!(cooperative_poll(&app, "workflow").await.is_null());
    let duplicate = request(
        &app,
        "POST",
        &control,
        json!({"reason":"replacement","cleanup_timeout_seconds":3600}),
    )
    .await;
    assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
    assert_eq!(
        duplicate.1["cancellation_request"]["request_id"],
        pending["request_id"]
    );
    assert_eq!(
        duplicate.1["cancellation_request"]["cleanup_deadline_at"],
        pending["cleanup_deadline_at"]
    );
    assert_eq!(run_history(&app, &workflow, &run).await, history);
    fresh.close().await;
    database.remove().await;
}

#[tokio::test]
async fn cooperative_delivery_cleanup_and_original_deadline_survive_fresh_runtime_pools() {
    for (phase, expired) in [
        ("lost_claim", false),
        ("pending_timer", false),
        ("pending_timer", true),
    ] {
        let database = TestDatabase::new().await;
        let a = database.open().await.unwrap();
        let b = database.open().await.unwrap();
        let app_a = router(a.clone());
        let app_b = router(b.clone());
        assert_eq!(request_protocol(&app_a,"POST","/api/worker/register",json!({"worker_id":"cleanup-worker",
            "task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":["echo-activity"],"capabilities":["cooperative_cancellation"]}),"1.20").await.0,StatusCode::CREATED);
        let started = start(&app_a, "cleanup-root").await;
        if phase == "lost_claim" {
            picked_up(&database).await;
        }
        let workflow = json!("cleanup-root");
        let run = started["run_id"].clone();
        if phase == "pending_timer" {
            let original = cooperative_poll(&app_a, "workflow").await;
            let completed = finish_task(
                &app_b,
                &original,
                json!([{"type":"start_timer","delay_seconds":60}]),
            )
            .await;
            assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
        }
        let prefix = run_history(&app_b, &workflow, &run).await;
        let timer_tasks = database.timer_task_states(&run).await;
        assert_eq!(timer_tasks.len(), usize::from(phase == "pending_timer"));
        let control = format!(
            "/api/workflows/cleanup-root/runs/{}/cancel",
            run.as_str().unwrap()
        );
        let accepted = request(
            &app_a,
            "POST",
            &control,
            json!({"reason":"original λ","cleanup_timeout_seconds":if expired {5} else {30}}),
        )
        .await;
        assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
        let pending = accepted.1["cancellation_request"].clone();
        let request_id = pending["request_id"].clone();
        let task = cooperative_poll(&app_b, "workflow").await;
        assert!(!task.is_null());
        let endpoint = format!(
            "/api/worker/workflow-tasks/{}/deliver-cancellation",
            task["task_id"].as_str().unwrap()
        );
        let delivery = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "request_id":request_id,"sequence":1,"call_kind":"timer","sequence_span":1});
        let before_delivery = run_history(&app_a, &workflow, &run).await;
        let mut wrong_request = delivery.clone();
        wrong_request["request_id"] = json!("replacement");
        let wrong = request_protocol(&app_a, "POST", &endpoint, wrong_request, "1.20").await;
        assert_eq!(wrong.0, StatusCode::CONFLICT);
        assert_eq!(wrong.1["reason"], "cancellation_request_mismatch");
        assert_eq!(run_history(&app_a, &workflow, &run).await, before_delivery);
        let delivered = request_protocol(&app_a, "POST", &endpoint, delivery.clone(), "1.20").await;
        assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
        assert_eq!(delivered.1["delivered"], true);
        assert_eq!(
            database.timer_task_states(&run).await,
            timer_tasks
                .into_iter()
                .map(|(id, _)| (id, "cancelled".to_owned()))
                .collect::<Vec<_>>(),
            "cancellation must retire the same original timer task at delivery"
        );
        let canonical_history = run_history(&app_a, &workflow, &run).await;
        let worker_history = request_protocol(&app_a, "POST",
            &format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]}), "1.20").await;
        assert_eq!(worker_history.0, StatusCode::OK, "{}", worker_history.1);
        let delivery_id = worker_history.1["history_events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["event_type"] == "CooperativeCancellationDelivered")
            .unwrap()["id"]
            .clone();
        assert!(delivery_id.as_str().is_some_and(|id| !id.is_empty()));
        let repeated = request_protocol(&app_b, "POST", &endpoint, delivery.clone(), "1.20").await;
        assert_eq!(untimed(repeated), untimed(delivered));
        assert_eq!(
            run_history(&app_b, &workflow, &run).await,
            canonical_history
        );
        let mut wrong_boundary = delivery;
        wrong_boundary["sequence"] = json!(2);
        assert_eq!(
            request_protocol(&app_a, "POST", &endpoint, wrong_boundary, "1.20")
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            run_history(&app_b, &workflow, &run).await,
            canonical_history
        );
        let requested = canonical_history
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["event_type"] == "CooperativeCancellationRequested")
            .unwrap();
        let Payload::Map(command) = ValueCodec::new()
            .unwrap()
            .decode(
                requested["payload"]["command"]["payload"]["blob"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
        else {
            panic!("official cancellation command map");
        };
        let context = command["cancellation"].clone();
        let renewal=request_protocol(&app_a,"POST",&format!("/api/worker/workflow-tasks/{}/heartbeat",task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]}),"1.20").await;
        assert_eq!(renewal.0, StatusCode::OK, "{}", renewal.1);
        assert_eq!(renewal.1["cancellation_request"]["request_id"], request_id);
        assert_eq!(
            renewal.1["cancellation_request"]["cleanup_deadline_at"],
            pending["cleanup_deadline_at"]
        );
        assert_eq!(renewal.1["cancellation_request"]["delivery_sequence"], 1);
        let cleanup_timer = finish_task(
            &app_a,
            &task,
            json!([{"type":"start_timer","delay_seconds":if expired {60} else {1}}]),
        )
        .await;
        assert_eq!(cleanup_timer.0, StatusCode::OK, "{}", cleanup_timer.1);
        let after_cleanup_started = run_history(&app_b, &workflow, &run).await;
        assert_eq!(
            after_cleanup_started.as_array().unwrap().last().unwrap()["payload"]["sequence"],
            2
        );
        a.close().await;
        b.close().await;
        let fresh = database.open().await.unwrap();
        let app = router(fresh.clone());
        let reopened_history = run_history(&app, &workflow, &run).await;
        let before_reopen = after_cleanup_started.as_array().unwrap();
        assert!(
            reopened_history
                .as_array()
                .unwrap()
                .starts_with(before_reopen)
        );
        let wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut cleanup_activity = Value::Null;
        if expired {
            loop {
                let described =
                    request(&app, "GET", "/api/workflows/cleanup-root", json!({})).await;
                assert_eq!(described.0, StatusCode::OK, "{}", described.1);
                if described.1["status"] == "cancelled" {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < wait_deadline,
                    "ordinary scheduler enforces original root deadline"
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        } else {
            let resumed = loop {
                let resumed = cooperative_poll(&app, "workflow").await;
                if !resumed.is_null() {
                    break resumed;
                }
                assert!(
                    tokio::time::Instant::now() < wait_deadline,
                    "ordinary cleanup timer fires"
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            };
            let arguments = envelope(Payload::Array(vec![
                Payload::Long(9007199254740993),
                context,
            ]));
            let scheduled=finish_task(&app,&resumed,json!([{"type":"schedule_activity","activity_type":"echo-activity","arguments":arguments}])).await;
            assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
            let activity = cooperative_poll(&app, "activity").await;
            assert!(!activity.is_null());
            cleanup_activity = activity.clone();
            let heartbeat_endpoint = format!(
                "/api/worker/activity-tasks/{}/heartbeat",
                activity["task_id"].as_str().unwrap()
            );
            let heartbeat = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],"details":{"request_id":request_id}});
            let before_heartbeat = run_history(&app, &workflow, &run).await;
            let status_endpoint = format!(
                "/api/worker/activity-tasks/{}/status",
                activity["task_id"].as_str().unwrap()
            );
            let status_body = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"]});
            let status = request(&app, "POST", &status_endpoint, status_body.clone()).await;
            assert_eq!(status.0, StatusCode::OK, "{}", status.1);
            assert_eq!(status.1["can_continue"], true);
            assert_eq!(status.1["cancel_requested"], false);
            assert_eq!(status.1["heartbeat_recorded"], false);
            assert_eq!(status.1["lease_expires_at"], activity["lease_expires_at"]);
            assert_eq!(status.1["last_heartbeat_at"], Value::Null);
            // A newly scheduled cleanup activity without explicit timeouts
            // uses the namespace's start-to-close fallback in both views.
            let deadlines = activity["deadlines"].as_object().expect("activity deadlines");
            assert_eq!(deadlines.len(), 1, "{deadlines:?}");
            assert!(deadlines["start_to_close"].is_string(), "{deadlines:?}");
            assert_eq!(status.1["deadlines"], activity["deadlines"]);
            let mut wrong_owner = status_body.clone();
            wrong_owner["lease_owner"] = json!("other-owner");
            assert_eq!(
                request_protocol(&app, "POST", &status_endpoint, wrong_owner, "1.20")
                    .await
                    .0,
                StatusCode::CONFLICT
            );
            let mut missing_attempt = status_body;
            missing_attempt["activity_attempt_id"] = json!("missing-attempt");
            assert_eq!(
                request_protocol(&app, "POST", &status_endpoint, missing_attempt, "1.20")
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(run_history(&app, &workflow, &run).await, before_heartbeat);
            let mut stale = heartbeat.clone();
            stale["activity_attempt_id"] = json!("stale-attempt");
            let refused = request_protocol(&app, "POST", &heartbeat_endpoint, stale, "1.20").await;
            assert_eq!(refused.0, StatusCode::CONFLICT);
            assert_eq!(refused.1["reason"], "stale_attempt");
            assert_eq!(run_history(&app, &workflow, &run).await, before_heartbeat);
            let recorded =
                request_protocol(&app, "POST", &heartbeat_endpoint, heartbeat, "1.20").await;
            assert_eq!(recorded.0, StatusCode::OK, "{}", recorded.1);
            assert_eq!(recorded.1["heartbeat_recorded"], true);
            let result = envelope(Payload::Long(9007199254740993));
            let completed=request_protocol(&app,"POST",&format!("/api/worker/activity-tasks/{}/complete",activity["task_id"].as_str().unwrap()),
                json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],"result":result}),"1.20").await;
            assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
            let resumed = cooperative_poll(&app, "workflow").await;
            let finished = finish_task(
                &app,
                &resumed,
                json!([{"type":"complete_workflow","result":result}]),
            )
            .await;
            assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
        }
        let history = run_history(&app, &workflow, &run).await;
        let events = history.as_array().unwrap();
        assert_eq!(
            &events[..prefix.as_array().unwrap().len()],
            prefix.as_array().unwrap()
        );
        let terminal = events.last().unwrap();
        assert_eq!(terminal["event_type"], "WorkflowCancelled");
        let cleanup = &terminal["payload"]["cancellation_cleanup"];
        assert_eq!(cleanup["request_id"], request_id);
        assert_eq!(
            cleanup["cleanup_deadline_at"],
            pending["cleanup_deadline_at"]
        );
        assert_eq!(cleanup["delivery_history_event_id"], delivery_id);
        assert_eq!(cleanup["delivery_sequence"], 1);
        assert_eq!(
            cleanup["outcome"],
            if expired {
                "deadline_expired"
            } else {
                "completed"
            }
        );
        let deadline =
            chrono::DateTime::parse_from_rfc3339(pending["cleanup_deadline_at"].as_str().unwrap())
                .unwrap();
        let finished =
            chrono::DateTime::parse_from_rfc3339(cleanup["finished_at"].as_str().unwrap()).unwrap();
        assert_eq!(finished >= deadline, expired);
        assert!(
            !events
                .iter()
                .any(|event| event["event_type"] == "WorkflowCompleted")
        );
        let types: Vec<_> = events
            .iter()
            .map(|event| event["event_type"].as_str().unwrap())
            .collect();
        let fixture: Value = serde_json::from_str(match (phase, expired) {
            (_, true) => {
                include_str!("Fixtures/Execution/cooperative-cleanup-deadline.json")
            }
            ("lost_claim", _) => include_str!(
                "Fixtures/Execution/cooperative-before-claim-cleanup.json"
            ),
            _ => include_str!(
                "Fixtures/Execution/cooperative-pending-timer-cleanup.json"
            ),
        })
        .unwrap();
        assert_eq!(json!(types), fixture["expected_events"]);
        let duplicate = request(
            &app,
            "POST",
            &control,
            json!({"reason":"replacement","cleanup_timeout_seconds":3600}),
        )
        .await;
        assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
        assert_eq!(duplicate.1["duplicate"], true);
        assert_eq!(
            duplicate.1["cancellation_request"]["cleanup_deadline_at"],
            pending["cleanup_deadline_at"]
        );
        assert_eq!(run_history(&app, &workflow, &run).await, history);
        for operation in ["heartbeat", "deliver-cancellation", "complete"] {
            let body = match operation {
                "deliver-cancellation" => {
                    json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                    "request_id":request_id,"sequence":1,"call_kind":"timer"})
                }
                "complete" => {
                    json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                    "commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})
                }
                _ => {
                    json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]})
                }
            };
            let late = request_protocol(
                &app,
                "POST",
                &format!(
                    "/api/worker/workflow-tasks/{}/{operation}",
                    task["task_id"].as_str().unwrap()
                ),
                body,
                "1.20",
            )
            .await;
            assert_eq!(late.0, StatusCode::CONFLICT, "{operation}: {}", late.1);
            assert_eq!(run_history(&app, &workflow, &run).await, history);
        }
        assert_eq!(
            database
                .cancellation_failure_count(
                    run.as_str().unwrap(),
                    terminal["payload"]["failure_id"].as_str().unwrap()
                )
                .await,
            1
        );
        let described = request(&app, "GET", "/api/workflows/cleanup-root", json!({})).await;
        assert_eq!(described.1["status"], "cancelled");
        assert_eq!(described.1["output_envelope"], Value::Null);
        let instant = |value: &Value| chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap();
        assert_eq!(instant(&cleanup["finished_at"]), instant(&described.1["closed_at"]));
        // PHP writes the cleanup's `finished_at` as the run's `closed_at`
        // string (`CancellationCascadeView`), so the two are equal as text.
        assert_eq!(cleanup["finished_at"], described.1["closed_at"]);
        if !cleanup_activity.is_null() {
            let observed = request_protocol(&app,"POST",
                &format!("/api/worker/activity-tasks/{}/status",cleanup_activity["task_id"].as_str().unwrap()),
                json!({"lease_owner":cleanup_activity["lease_owner"],"activity_attempt_id":cleanup_activity["activity_attempt_id"]}),"1.20").await;
            assert_eq!(observed.0, StatusCode::OK, "{}", observed.1);
            assert_eq!(observed.1["can_continue"], false);
            assert_eq!(observed.1["cancel_requested"], true);
            assert_eq!(observed.1["reason"], "run_cancelled");
            assert_eq!(observed.1["lease_expires_at"], Value::Null);
            assert_eq!(run_history(&app, &workflow, &run).await, history);
        }
        fresh.close().await;
        let recovered = database.open().await.unwrap();
        assert_eq!(
            run_history(&router(recovered.clone()), &workflow, &run).await,
            history
        );
        recovered.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn immediate_cancellation_and_termination_close_original_work_once_and_survive_fresh_pools() {
    // Cancel closes only a run that no worker has taken. Terminate closes any.
    for (command, phase) in [("cancel", "before_claim"), ("terminate", "before_claim"), ("terminate", "pending_timer"), ("terminate", "leased_activity")] {
        let (closed, requested_event, terminal_event, failure_type) = if command == "cancel" {
            (
                "cancelled",
                "CancelRequested",
                "WorkflowCancelled",
                "workflow_cancelled",
            )
        } else {
            (
                "terminated",
                "TerminateRequested",
                "WorkflowTerminated",
                "workflow_terminated",
            )
        };
        let database = TestDatabase::new().await;
        let runtime_a = database.open().await.unwrap();
        let runtime_b = database.open().await.unwrap();
        let app_a = router(runtime_a.clone());
        let app_b = router(runtime_b.clone());
        register(
            &app_a,
            "cancel-a",
            json!(["echo"]),
            json!(["echo-activity"]),
        )
        .await;
        register(
            &app_b,
            "cancel-b",
            json!(["echo"]),
            json!(["echo-activity"]),
        )
        .await;
        let started = start(&app_a, phase).await;
        let workflow = json!(phase);
        let run = started["run_id"].clone();
        let path = format!(
            "/api/workflows/{phase}/runs/{}/{command}",
            run.as_str().unwrap()
        );
        let mut activity_task = Value::Null;
        if phase != "before_claim" {
            let task = poll(&app_a, "cancel-a", "workflow").await;
            let scheduling = if phase == "pending_timer" {
                json!({"type":"start_timer","delay_seconds":60})
            } else {
                json!({"type":"schedule_activity","activity_type":"echo-activity","arguments":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))})
            };
            let completed = finish_task(&app_a, &task, json!([scheduling])).await;
            assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
            if phase == "leased_activity" {
                activity_task = poll(&app_b, "cancel-b", "activity").await;
                assert!(!activity_task.is_null());
            }
        }
        let prefix = run_history(&app_b, &workflow, &run).await;
        let wrong_run = request(
            &app_b,
            "POST",
            &format!("/api/workflows/{phase}/runs/another-run/{command}"),
            json!({"reason":"replacement"}),
        )
        .await;
        if command == "cancel" {
            assert_eq!((wrong_run.0, &wrong_run.1["reason"]), (StatusCode::NOT_FOUND, &json!("run_not_found")), "{}", wrong_run.1);
        } else {
            assert_eq!(wrong_run.0, StatusCode::CONFLICT);
            assert_eq!(wrong_run.1["reason"], "historical_run_command_rejected");
        }
        let too_long = json!({"reason":"λ".repeat(1001)});
        let invalid_reason = if command == "cancel" {
            request_refused(&app_b, "POST", &path, too_long, "reason too long").await
        } else {
            request(&app_b, "POST", &path, too_long).await
        };
        assert_eq!(invalid_reason.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(run_history(&app_b, &workflow, &run).await, prefix);
        // Published HTTP normalizes the reason before validation. Embedded
        // attemptCancel preserves its reason; the shared fixture declares both.
        let body = json!({"reason":" \t\u{a0}parity cancellation λ\u{200b}\u{1d173}\r\n"});
        let (left, right) = tokio::join!(
            request(&app_a, "POST", &path, body.clone()),
            request(&app_b, "POST", &path, body.clone())
        );
        assert_eq!(
            [left.0, right.0]
                .iter()
                .filter(|s| **s == StatusCode::OK)
                .count(),
            1,
            "{left:?} {right:?}"
        );
        assert_eq!(
            [left.0, right.0]
                .iter()
                .filter(|s| **s == StatusCode::CONFLICT)
                .count(),
            1
        );
        let accepted = if left.0 == StatusCode::OK {
            left.1
        } else {
            right.1
        };
        assert_eq!(accepted["outcome"], closed);
        let history = run_history(&app_a, &workflow, &run).await;
        let events = history.as_array().unwrap();
        assert_eq!(
            &events[..prefix.as_array().unwrap().len()],
            prefix.as_array().unwrap()
        );
        let requested = &events[prefix.as_array().unwrap().len()];
        let terminal = events.last().unwrap();
        assert_eq!(requested["event_type"], requested_event);
        assert_eq!(requested["payload"]["command_type"], command);
        assert_eq!(terminal["event_type"], terminal_event);
        assert_eq!(terminal["payload"]["closed_reason"], closed);
        assert_eq!(terminal["payload"]["failure_category"], closed);
        assert_eq!(
            terminal["payload"]["message"],
            format!("Workflow {closed}: parity cancellation λ")
        );
        assert_eq!(
            requested["payload"]["workflow_command_id"],
            terminal["payload"]["workflow_command_id"]
        );
        if command == "terminate" {
            assert_eq!(terminal["payload"]["workflow_command_id"], accepted["command_id"]);
        }
        assert_eq!(terminal["payload"]["reason"], "parity cancellation λ");
        assert_eq!(terminal["payload"]["exception_type"], failure_type);
        assert_eq!(
            database
                .terminal_failure_count(
                    run.as_str().unwrap(),
                    terminal["payload"]["failure_id"].as_str().unwrap(),
                    closed
                )
                .await,
            1
        );
        if phase == "pending_timer" {
            let scheduled = &events[2]["payload"];
            let cancelled = &events[4]["payload"];
            assert_eq!(events[4]["event_type"], "TimerCancelled");
            for field in ["timer_id", "sequence", "delay_seconds", "fire_at"] {
                assert_eq!(cancelled[field], scheduled[field]);
            }
        }
        let stale_path = format!(
            "/api/worker/activity-tasks/{}/complete",
            activity_task["task_id"].as_str().unwrap_or("unused")
        );
        let stale_body = json!({"lease_owner":activity_task["lease_owner"],"activity_attempt_id":activity_task["activity_attempt_id"],"result":envelope(Payload::Long(9007199254740993))});
        if phase == "leased_activity" {
            let cancelled = &events[5]["payload"];
            assert_eq!(events[5]["event_type"], "ActivityCancelled");
            assert_eq!(
                cancelled["activity_execution_id"],
                activity_task["activity_execution_id"]
            );
            assert_eq!(
                cancelled["activity_attempt_id"],
                activity_task["activity_attempt_id"]
            );
            assert_eq!(
                cancelled["activity_attempt"]["task_id"],
                activity_task["task_id"]
            );
            assert_eq!(
                cancelled["activity_attempt"]["lease_expires_at"],
                Value::Null
            );
            let stale = request(&app_a, "POST", &stale_path, stale_body.clone()).await;
            assert_eq!(stale.0, StatusCode::CONFLICT, "{}", stale.1);
            assert_eq!(stale.1["reason"], format!("run_{closed}"));
            assert_eq!(stale.1["run_status"], closed);
            assert_eq!(stale.1["recorded"], false);
            assert_eq!(stale.1["task_id"], activity_task["task_id"]);
            assert_eq!(
                stale.1["activity_attempt_id"],
                activity_task["activity_attempt_id"]
            );
        }
        runtime_a.close().await;
        let runtime_c = database.open().await.unwrap();
        let app_c = router(runtime_c.clone());
        let repeated = request(
            &app_c,
            "POST",
            &path,
            json!({"reason":"replacement reason"}),
        )
        .await;
        assert_eq!(repeated.0, StatusCode::CONFLICT, "{}", repeated.1);
        assert_eq!(repeated.1["reason"], "run_not_active");
        let description = request(
            &app_c,
            "GET",
            &format!("/api/workflows/{phase}"),
            Value::Null,
        )
        .await
        .1;
        assert_eq!(description["status"], closed);
        assert_eq!(description["status_bucket"], "failed");
        assert_eq!(description["is_terminal"], true);
        assert_eq!(description["closed_reason"], closed);
        assert_eq!(
            ValueCodec::new()
                .unwrap()
                .decode(description["input_envelope"]["blob"].as_str().unwrap())
                .unwrap(),
            Payload::Array(vec![Payload::Long(9007199254740993)])
        );
        assert!(poll(&app_c, "cancel-a", "workflow").await.is_null());
        assert!(poll(&app_c, "cancel-a", "activity").await.is_null());
        if phase == "leased_activity" {
            assert_eq!(
                request(&app_c, "POST", &stale_path, stale_body).await.0,
                StatusCode::CONFLICT
            );
        }
        assert_eq!(run_history(&app_c, &workflow, &run).await, history);
        assert_eq!(
            database
                .terminal_failure_count(
                    run.as_str().unwrap(),
                    terminal["payload"]["failure_id"].as_str().unwrap(),
                    closed
                )
                .await,
            1
        );
        runtime_b.close().await;
        runtime_c.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn completion_survives_restart_and_duplicate_receipt_adds_no_history() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "persistent").await;
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let task = poll(&app, "worker", "workflow").await;
    let body = completion(
        &task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]),
    );
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let outcome = request(&app, "POST", &path, body.clone()).await;
    assert_eq!(outcome.0, StatusCode::OK, "{}", outcome.1);
    assert_eq!(outcome.1["recorded"], true);
    assert_eq!(
        request(&app, "POST", &path, body.clone()).await.1["recorded"],
        false
    );
    let mut conflicting = body;
    conflicting["commands"][0]["result"] = envelope(Payload::Long(42));
    assert_eq!(
        request(&app, "POST", &path, conflicting).await.0,
        StatusCode::CONFLICT
    );
    runtime.close().await;
    let reopened = database.open().await.unwrap();
    let app = router(reopened.clone());
    let description = request(&app, "GET", "/api/workflows/persistent", Value::Null).await;
    assert_eq!(description.1["status"], "completed");
    let codec = ValueCodec::new().unwrap();
    assert_eq!(
        codec
            .decode(description.1["output_envelope"]["blob"].as_str().unwrap())
            .unwrap(),
        Payload::Long(9007199254740993)
    );
    let first = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/persistent/runs/{}/history?page_size=2",
            started["run_id"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await
    .1;
    assert_eq!(first["events"].as_array().unwrap().len(), 2);
    let next = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/persistent/runs/{}/history?page_size=2&next_page_token={}",
            started["run_id"].as_str().unwrap(),
            first["next_page_token"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await
    .1;
    assert_eq!(next["events"].as_array().unwrap().len(), 1);
    assert_eq!(next["events"][0]["event_type"], "WorkflowCompleted");
    reopened.close().await;
    database.remove().await;
}

#[tokio::test]
async fn independent_nodes_claim_once_and_revoked_attempt_cannot_commit() {
    let database = TestDatabase::new().await;
    let node_a = database.open().await.unwrap();
    let node_b = database.open().await.unwrap();
    let app_a = router(node_a.clone());
    let app_b = router(node_b.clone());
    start(&app_a, "fenced").await;
    register(&app_a, "worker-a", json!(["echo"]), json!([])).await;
    register(&app_b, "worker-b", json!(["echo"]), json!([])).await;
    let (a, b) = tokio::join!(
        poll(&app_a, "worker-a", "workflow"),
        poll(&app_b, "worker-b", "workflow")
    );
    assert_ne!(
        a.is_null(),
        b.is_null(),
        "exactly one node obtains the durable claim"
    );
    let old = if a.is_null() { b } else { a };
    let owner = old["lease_owner"].as_str().unwrap();
    request(
        &app_a,
        "DELETE",
        &format!("/api/workers/{owner}"),
        Value::Null,
    )
    .await;
    let new_owner = if owner == "worker-a" {
        "worker-b"
    } else {
        "worker-a"
    };
    let new = poll(&app_b, new_owner, "workflow").await;
    assert_eq!(new["task_id"], old["task_id"]);
    assert_eq!(new["workflow_task_attempt"], 2);
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        old["task_id"].as_str().unwrap()
    );
    let commands = json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]);
    assert_eq!(
        request(&app_a, "POST", &path, completion(&old, commands.clone()))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app_b, "POST", &path, completion(&new, commands))
            .await
            .0,
        StatusCode::OK
    );
    node_a.close().await;
    node_b.close().await;
    database.remove().await;
}

#[tokio::test]
async fn reported_activity_failure_commits_one_persistent_retry_and_fences_old_outcomes() {
    let database = TestDatabase::new().await;
    let node_a = database.open().await.unwrap();
    let node_b = database.open().await.unwrap();
    let app_a = router(node_a.clone());
    let app_b = router(node_b.clone());
    let started = start(&app_a, "retry").await;
    register(&app_a, "worker", json!(["echo"]), json!(["retry-activity"])).await;
    let workflow = poll(&app_a, "worker", "workflow").await;
    let arguments = envelope(Payload::Array(vec![Payload::Long(9007199254740993)]));
    let policy = json!({"max_attempts":2,"backoff_seconds":[1],"non_retryable_error_types":[]});
    // A digit string such as "2" is an integer to PHP, and PHP ignores an
    // unknown retry policy key. A backoff too large for a timestamp is
    // native's own refusal; PHP accepts it.
    for invalid in [
        json!({"max_attempts":0}),
        json!({"max_attempts":1.5}),
        json!({"max_attempts":2,"backoff_seconds":[-1]}),
        json!({"max_attempts":2,"backoff_seconds":[i64::MAX]}),
        json!({"max_attempts":2,"non_retryable_error_types":[17]}),
    ] {
        let refused = finish_task(&app_a,&workflow,json!([{"type":"schedule_activity","activity_type":"retry-activity","arguments":arguments,"retry_policy":invalid}])).await;
        assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
        assert!(poll(&app_b, "worker", "activity").await.is_null());
        assert_eq!(
            run_history(&app_b, &started["workflow_id"], &started["run_id"])
                .await
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
    let scheduled = finish_task(&app_a, &workflow, json!([{"type":"schedule_activity","activity_type":"retry-activity","arguments":arguments,"retry_policy":policy}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let first = poll(&app_a, "worker", "activity").await;
    assert_eq!(first["attempt_number"], 1);
    let fail_path = format!(
        "/api/worker/activity-tasks/{}/fail",
        first["task_id"].as_str().unwrap()
    );
    let fail = json!({"lease_owner":"worker","activity_attempt_id":first["activity_attempt_id"],"failure":{"type":"RuntimeException","message":"retry λ","non_retryable":false}});
    let wrong_owner = json!({"lease_owner":"wrong","activity_attempt_id":first["activity_attempt_id"],"failure":fail["failure"]});
    assert_eq!(
        request(&app_b, "POST", &fail_path, wrong_owner).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        run_history(&app_b, &started["workflow_id"], &started["run_id"])
            .await
            .as_array()
            .unwrap()
            .len(),
        4
    );
    // One of two identical concurrent failures records the outcome; the
    // other finds the attempt closed and gets PHP's stale-attempt receipt.
    let (one, two) = tokio::join!(
        request(&app_a, "POST", &fail_path, fail.clone()),
        request(&app_b, "POST", &fail_path, fail.clone())
    );
    let (receipt, stale) = if one.0 == StatusCode::OK { (one, two) } else { (two, one) };
    assert_eq!((receipt.0, &receipt.1["recorded"]), (StatusCode::OK, &json!(true)), "{}", receipt.1);
    assert_eq!((stale.0, &stale.1["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{}", stale.1);
    let receipt = receipt.1;
    let original = run_history(&app_b, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(original.as_array().unwrap().len(), 5);
    let retry = &original[4]["payload"];
    assert_eq!(retry["retry_task_id"], receipt["next_task_id"]);
    assert_eq!(retry["retry_of_task_id"], first["task_id"]);
    assert_eq!(
        retry["retry_after_attempt_id"],
        first["activity_attempt_id"]
    );
    assert_eq!(retry["activity_attempt"]["status"], "failed");
    assert!(poll(&app_b, "worker", "workflow").await.is_null());
    assert!(
        poll(&app_b, "worker", "activity").await.is_null(),
        "retry waits the actual one-second backoff"
    );
    // A different late outcome from the failed attempt is stale, as in PHP.
    let mut conflicting = fail.clone();
    conflicting["failure"]["message"] = json!("different");
    let refused = request(&app_b, "POST", &fail_path, conflicting).await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    let mut receipt = untimed(refused).1;
    assert!(receipt.as_object_mut().unwrap().remove("server_capabilities").is_some(), "worker protocol fields");
    assert_eq!(
        receipt,
        json!({"task_id":first["task_id"],"activity_attempt_id":first["activity_attempt_id"],
            "outcome":"failed","recorded":false,"reason":"stale_attempt","next_task_id":null,"protocol_version":"1.20"})
    );
    let old_complete_path = format!(
        "/api/worker/activity-tasks/{}/complete",
        first["task_id"].as_str().unwrap()
    );
    let old_complete = json!({"lease_owner":"worker","activity_attempt_id":first["activity_attempt_id"],"result":envelope(Payload::Long(-1))});
    let refused = request(&app_b, "POST", &old_complete_path, old_complete.clone()).await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(refused.1["reason"], "stale_attempt");
    assert_eq!(refused.1["attempt_status"], "failed");
    assert_eq!(refused.1["task_status"], "completed");
    node_a.close().await;
    let recovered = database.open().await.unwrap();
    let app_c = router(recovered.clone());
    let available =
        chrono::DateTime::parse_from_rfc3339(retry["retry_available_at"].as_str().unwrap())
            .unwrap();
    let wait = (available.with_timezone(&chrono::Utc) - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    tokio::time::sleep(wait + std::time::Duration::from_millis(10)).await;
    let (left, right) = tokio::join!(
        poll(&app_b, "worker", "activity"),
        poll(&app_c, "worker", "activity")
    );
    assert_ne!(
        left.is_null(),
        right.is_null(),
        "one retry claim across independent nodes"
    );
    let second = if left.is_null() { right } else { left };
    assert_eq!(second["task_id"], retry["retry_task_id"]);
    assert_eq!(
        second["activity_execution_id"],
        first["activity_execution_id"]
    );
    assert_eq!(second["idempotency_key"], first["idempotency_key"]);
    assert_eq!(second["run_id"], started["run_id"]);
    assert_eq!(second["arguments"], arguments);
    assert_eq!(second["attempt_number"], 2);
    assert_ne!(second["activity_attempt_id"], first["activity_attempt_id"]);
    // While the retry runs, the first attempt's late result is still the
    // stale receipt PHP returns to that attempt's owner.
    let refused = request(&app_b, "POST", &old_complete_path, old_complete.clone()).await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    let mut receipt = untimed(refused).1;
    assert!(receipt.as_object_mut().unwrap().remove("server_capabilities").is_some(), "worker protocol fields");
    assert_eq!(
        receipt,
        json!({"task_id":first["task_id"],"activity_attempt_id":first["activity_attempt_id"],
            "outcome":"completed","recorded":false,"reason":"stale_attempt","next_task_id":null,
            "lease_owner":"worker","activity_status":"running","attempt_status":"failed","task_status":"completed",
            "protocol_version":"1.20"})
    );
    assert_eq!(
        request(&app_b, "POST", &old_complete_path, old_complete)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app_c, "POST", &fail_path, fail.clone()).await.1["recorded"],
        false
    );
    assert!(poll(&app_b, "worker", "workflow").await.is_null());
    let complete_path = format!(
        "/api/worker/activity-tasks/{}/complete",
        second["task_id"].as_str().unwrap()
    );
    assert_eq!(
        run_history(&app_b, &started["workflow_id"], &started["run_id"])
            .await
            .as_array()
            .unwrap()
            .len(),
        6
    );
    let result = envelope(Payload::Long(9007199254740993));
    let complete = json!({"lease_owner":"worker","activity_attempt_id":second["activity_attempt_id"],"result":result});
    assert_eq!(
        request(&app_c, "POST", &complete_path, complete.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app_b, "POST", &complete_path, complete).await.1["recorded"],
        false
    );
    let (left, right) = tokio::join!(
        poll(&app_b, "worker", "workflow"),
        poll(&app_c, "worker", "workflow")
    );
    assert_ne!(
        left.is_null(),
        right.is_null(),
        "one parent resumption after the successful retry"
    );
    let resumed = if left.is_null() { right } else { left };
    assert_eq!(resumed["history_events"].as_array().unwrap().len(), 7);
    let completed = finish_task(
        &app_c,
        &resumed,
        json!([{"type":"complete_workflow","result":result}]),
    )
    .await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    let history = run_history(&app_b, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(history.as_array().unwrap().len(), 8);
    assert_eq!(
        history[4], original[4],
        "retry receipt/history remains immutable after recovery"
    );
    assert_eq!(
        request(&app_b, "POST", &fail_path, fail).await.1["recorded"],
        false
    );
    assert_eq!(
        run_history(&app_b, &started["workflow_id"], &started["run_id"]).await,
        history
    );
    node_b.close().await;
    recovered.close().await;
    database.remove().await;
}

#[tokio::test]
async fn terminal_activity_failures_resume_once_and_preserve_original_failure() {
    // Budget exhaustion, exact filters, explicit report and default policy.
    for (policy, count, reported_non_retryable, non_retryable) in [
        (
            json!({"max_attempts":2,"backoff_seconds":[0],"non_retryable_error_types":[]}),
            2,
            false,
            false,
        ),
        (
            json!({"max_attempts":3,"backoff_seconds":[1],"non_retryable_error_types":["RuntimeException"]}),
            1,
            false,
            true,
        ),
        (
            json!({"max_attempts":3,"backoff_seconds":[1],"non_retryable_error_types":[]}),
            1,
            true,
            true,
        ),
        (json!({"max_attempts":1}), 1, false, false),
    ] {
        let database = TestDatabase::new().await;
        let node_a = database.open().await.unwrap();
        let node_b = database.open().await.unwrap();
        let app_a = router(node_a.clone());
        let app_b = router(node_b.clone());
        let started = start(&app_a, "terminal").await;
        register(
            &app_a,
            "worker",
            json!(["echo"]),
            json!(["terminal-activity"]),
        )
        .await;
        let workflow = poll(&app_a, "worker", "workflow").await;
        let arguments = envelope(Payload::Array(vec![Payload::Long(9007199254740993)]));
        let scheduled = finish_task(&app_a, &workflow, json!([{"type":"schedule_activity","activity_type":"terminal-activity","arguments":arguments,"retry_policy":policy}])).await;
        assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
        let first = poll(&app_a, "worker", "activity").await;
        let mut last = first.clone();
        let failure = json!({"type":"RuntimeException","message":"terminal λ","non_retryable":reported_non_retryable});
        if count == 2 {
            let path = format!(
                "/api/worker/activity-tasks/{}/fail",
                first["task_id"].as_str().unwrap()
            );
            let receipt = request(&app_a, "POST", &path, json!({"lease_owner":"worker","activity_attempt_id":first["activity_attempt_id"],"failure":failure})).await;
            assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
            assert!(poll(&app_b, "worker", "workflow").await.is_null());
            last = poll(&app_b, "worker", "activity").await;
            assert_eq!(last["task_id"], receipt.1["next_task_id"]);
            assert_eq!(
                last["activity_execution_id"],
                first["activity_execution_id"]
            );
            assert_ne!(last["activity_attempt_id"], first["activity_attempt_id"]);
        }
        assert_eq!(last["attempt_number"], count);
        assert_eq!(last["arguments"], arguments);
        let path = format!(
            "/api/worker/activity-tasks/{}/fail",
            last["task_id"].as_str().unwrap()
        );
        let body = json!({"lease_owner":"worker","activity_attempt_id":last["activity_attempt_id"],"failure":failure});
        let mut wrong = body.clone();
        wrong["activity_attempt_id"] = json!("wrong-attempt");
        assert_eq!(
            request(&app_b, "POST", &path, wrong).await.0,
            StatusCode::CONFLICT
        );
        // One of two identical concurrent failures records the outcome; the
        // other gets PHP's stale-attempt receipt.
        let (one, two) = tokio::join!(
            request(&app_a, "POST", &path, body.clone()),
            request(&app_b, "POST", &path, body.clone())
        );
        let (receipt, stale) = if one.0 == StatusCode::OK { (one, two) } else { (two, one) };
        assert_eq!((receipt.0, &receipt.1["recorded"]), (StatusCode::OK, &json!(true)), "{}", receipt.1);
        assert_eq!((stale.0, &stale.1["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{}", stale.1);
        let receipt = receipt.1;
        let original = run_history(&app_b, &started["workflow_id"], &started["run_id"]).await;
        let terminal = &original.as_array().unwrap().last().unwrap()["payload"];
        assert_eq!(
            original.as_array().unwrap().last().unwrap()["event_type"],
            "ActivityFailed"
        );
        assert_eq!(
            original
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["event_type"] == "ActivityFailed")
                .count(),
            1
        );
        assert_eq!(
            terminal["activity_execution_id"],
            first["activity_execution_id"]
        );
        assert_eq!(terminal["activity_attempt_id"], last["activity_attempt_id"]);
        assert_eq!(terminal["attempt_number"], count);
        assert_eq!(terminal["activity"]["status"], "failed");
        assert_eq!(terminal["non_retryable"], non_retryable);
        assert_eq!(terminal["failure_category"], "activity");
        assert_eq!(terminal["message"], "terminal λ");
        assert_eq!(terminal["exception_type"], "RuntimeException");
        assert_eq!(
            terminal["exception"],
            json!({"type":"RuntimeException","message":"terminal λ","code":0,"non_retryable":reported_non_retryable})
        );
        assert!(
            terminal["failure_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(
            database
                .failure_count(
                    first["activity_execution_id"].as_str().unwrap(),
                    terminal["failure_id"].as_str().unwrap(),
                    non_retryable
                )
                .await,
            1,
            "original failure row and public history must agree"
        );
        assert!(poll(&app_b, "worker", "activity").await.is_null());
        let mut conflicting = body.clone();
        conflicting["failure"]["message"] = json!("different");
        assert_eq!(
            request(&app_b, "POST", &path, conflicting).await.0,
            StatusCode::CONFLICT
        );
        for claim in [&first, &last] {
            let stale = format!(
                "/api/worker/activity-tasks/{}/complete",
                claim["task_id"].as_str().unwrap()
            );
            assert_eq!(request(&app_b, "POST", &stale, json!({"lease_owner":"worker","activity_attempt_id":claim["activity_attempt_id"],"result":envelope(Payload::Null)})).await.0, StatusCode::CONFLICT);
        }
        node_a.close().await;
        let recovered = database.open().await.unwrap();
        let app_c = router(recovered.clone());
        assert_eq!(
            request(&app_c, "POST", &path, body.clone()).await.1["recorded"],
            false
        );
        assert_eq!(
            run_history(&app_c, &started["workflow_id"], &started["run_id"]).await,
            original
        );
        let (left, right) = tokio::join!(
            poll(&app_b, "worker", "workflow"),
            poll(&app_c, "worker", "workflow")
        );
        assert_ne!(
            left.is_null(),
            right.is_null(),
            "one terminal parent resumption across nodes"
        );
        let resumed = if left.is_null() { right } else { left };
        assert_eq!(resumed["task_id"], receipt["next_task_id"]);
        assert_eq!(resumed["run_id"], started["run_id"]);
        let worker_events = resumed["history_events"].as_array().unwrap();
        assert_eq!(
            worker_events.last().unwrap()["workflow_task_id"],
            last["task_id"]
        );
        let event_ids: std::collections::HashSet<_> = worker_events
            .iter()
            .map(|event| event["id"].as_str().filter(|id| !id.is_empty()).unwrap())
            .collect();
        assert_eq!(event_ids.len(), worker_events.len());
        // Both histories carry the same durable event payload. The public
        // control view also exposes portable failure metadata.
        let control_events: Vec<_> = worker_events
            .iter()
            .map(|event| {
                json!({
                    "sequence":event["sequence"],"event_type":event["event_type"],
                    "timestamp":event["recorded_at"],"payload":event["payload"],"principal":event_principal(&event["payload"])
                })
            })
            .collect();
        let mut public_history = original.clone();
        for event in public_history.as_array_mut().unwrap() {
            if matches!(event["event_type"].as_str(), Some("ActivityFailed" | "ActivityRetryScheduled")) {
                assert_eq!(event["failure_type"], "RuntimeException");
                event.as_object_mut().unwrap().remove("failure_type");
            }
        }
        assert_eq!(json!(control_events), public_history);
        let result = envelope(Payload::Long(9007199254740993));
        assert_eq!(
            finish_task(
                &app_c,
                &resumed,
                json!([{"type":"complete_workflow","result":result}])
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            finish_task(
                &app_b,
                &resumed,
                json!([{"type":"complete_workflow","result":result}])
            )
            .await
            .1["recorded"],
            false
        );
        let completed = run_history(&app_c, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(
            completed.as_array().unwrap().last().unwrap()["event_type"],
            "WorkflowCompleted"
        );
        assert_eq!(
            request(&app_b, "POST", &path, body).await.1["recorded"],
            false
        );
        assert_eq!(
            run_history(&app_b, &started["workflow_id"], &started["run_id"]).await,
            completed
        );
        assert!(poll(&app_b, "worker", "workflow").await.is_null());
        assert!(poll(&app_c, "worker", "activity").await.is_null());
        node_b.close().await;
        recovered.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn activity_commit_wakes_replay_and_stale_activity_attempt_is_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    start(&app, "activity").await;
    register(&app, "worker", json!(["echo"]), json!(["activity-echo"])).await;
    let task = poll(&app, "worker", "workflow").await;
    let path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        task["task_id"].as_str().unwrap()
    );
    let schedule = json!({"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))});
    // A later unsupported effect must roll back the whole batch.
    assert_eq!(
        request(
            &app,
            "POST",
            &path,
            completion(
                &task,
                json!([schedule.clone(),{"type":"unimplemented_effect"}])
            )
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(poll(&app, "worker", "activity").await.is_null());
    // Published PHP 2.11.1's answers: its transport rules, then its command
    // normalizer. A delay too large for a timestamp is native's own refusal;
    // PHP wraps it into the past and fires the timer at once.
    let normalizer = "Start timer commands require a non-negative integer delay_seconds.";
    for (delay, reason, message) in [
        (json!(-1), "validation_failed", Some("The commands.1.delay_seconds field must be at least 0.")),
        (json!(1.5), "validation_failed", Some("The commands.1.delay_seconds field must be an integer.")),
        (json!("5"), "validation_failed", Some("The commands.1.delay_seconds field must be an integer.")),
        (json!(true), "validation_failed", Some("The commands.1.delay_seconds field must be an integer.")),
        (Value::Null, "validation_failed", Some(normalizer)),
        (json!(i64::MAX), "invalid_timer_delay", None),
    ] {
        let outcome = request(
            &app,
            "POST",
            &path,
            completion(
                &task,
                json!([schedule.clone(),{"type":"start_timer","delay_seconds":delay}]),
            ),
        )
        .await;
        assert_eq!(outcome.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", outcome.1);
        assert_eq!(outcome.1["reason"], reason, "{}", outcome.1);
        if let Some(message) = message {
            assert_eq!(outcome.1["errors"]["commands.1.delay_seconds"], json!([message]), "{}", outcome.1);
        }
        assert!(poll(&app, "worker", "activity").await.is_null());
    }
    assert_eq!(
        request(&app, "POST", &path, completion(&task, json!([schedule])))
            .await
            .0,
        StatusCode::OK
    );
    let activity = poll(&app, "worker", "activity").await;
    let path = format!(
        "/api/worker/activity-tasks/{}/complete",
        activity["task_id"].as_str().unwrap()
    );
    let mut body = json!({"lease_owner":"worker","activity_attempt_id":"wrong-attempt","result":envelope(Payload::Long(7))});
    assert_eq!(
        request(&app, "POST", &path, body.clone()).await.0,
        StatusCode::CONFLICT
    );
    body["activity_attempt_id"] = activity["activity_attempt_id"].clone();
    assert_eq!(
        request(&app, "POST", &path, body.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app, "POST", &path, body).await.1["recorded"],
        false
    );
    let resumed = poll(&app, "worker", "workflow").await;
    let types: Vec<_> = resumed["history_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "StartAccepted",
            "WorkflowStarted",
            "ActivityScheduled",
            "ActivityStarted",
            "ActivityCompleted"
        ]
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn repeated_poll_retains_the_original_claim_and_worker_history_paginates() {
    let database = TestDatabase::new().await;
    let node_a = database.open().await.unwrap();
    let node_b = database.open().await.unwrap();
    let app_a = router(node_a.clone());
    let app_b = router(node_b.clone());
    start(&app_a, "first").await;
    start(&app_a, "second").await;
    register(&app_a, "worker", json!(["echo"]), json!([])).await;
    let body = json!({"worker_id":"worker","task_queue":"test","timeout_seconds":0,"history_page_size":1,"poll_request_id":"same-request"});
    let a = request(
        &app_a,
        "POST",
        "/api/worker/workflow-tasks/poll",
        body.clone(),
    )
    .await;
    let b = request(&app_b, "POST", "/api/worker/workflow-tasks/poll", body).await;
    assert_eq!(a.0, StatusCode::OK);
    assert_poll_replay(
        &a.1, &b.1,
        "retry on another process obtains the original task/snapshot/fence"
    );
    let task = &a.1["task"];
    assert_eq!(task["history_events"].as_array().unwrap().len(), 1);
    assert_eq!(task["total_history_events"], 2);
    let page = request(&app_b,"POST",&format!("/api/worker/workflow-tasks/{}/history",task["task_id"].as_str().unwrap()),json!({
        "lease_owner":"worker","workflow_task_attempt":1,"next_history_page_token":task["next_history_page_token"]})).await;
    assert_eq!(page.0, StatusCode::OK);
    assert_eq!(page.1["history_events"][0]["event_type"], "WorkflowStarted");
    assert!(page.1["next_history_page_token"].is_null());
    let next = poll(&app_b, "worker", "workflow").await;
    assert_ne!(next["task_id"], task["task_id"]);
    node_a.close().await;
    node_b.close().await;
    database.remove().await;
}

#[tokio::test]
async fn existing_php_database_is_refused_without_changes() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("php.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", database.display()))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE workflow_runs (id TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workflow_runs VALUES ('php-preserved')")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let before = std::fs::read(&database).unwrap();
    assert!(
        Runtime::open(
            database.to_str().unwrap(),
            "test-token".into(),
        )
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
    assert!(!database.with_extension("sqlite-wal").exists());
}

#[tokio::test]
async fn readiness_and_startup_refuse_a_marker_with_incomplete_tables() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    assert_eq!(
        request(&app, "GET", "/api/ready", Value::Null).await.0,
        StatusCode::OK
    );
    database.execute("DROP TABLE dw_poll_receipts").await;
    assert_eq!(
        request(&app, "GET", "/api/ready", Value::Null).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    runtime.close().await;
    assert!(database.open().await.is_err());
    database.remove().await;
}

#[tokio::test]
async fn authentication_precedes_protocol_and_namespace_checks() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/workflows/missing")
                .header("x-namespace", "other")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    let namespace = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/workflows/missing")
                .header("authorization", "Bearer test-token")
                .header("x-durable-workflow-control-plane-version", "2")
                .header("x-namespace", "other")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(namespace.status(), StatusCode::NOT_FOUND);
    // A namespace without registered definitions infers each value's type.
    let attributed = request(&app,"POST","/api/workflows",json!({"workflow_id":"attributed","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Null),"search_attributes":{"Stage":"accepted"}})).await;
    assert_eq!(attributed.0, StatusCode::CREATED, "{}", attributed.1);
    let described = request(&app, "GET", "/api/workflows/attributed", Value::Null).await;
    assert_eq!(described.1["search_attributes"], json!({"Stage": "accepted"}), "{}", described.1);
    runtime.close().await;
    database.remove().await;
}

/// The server router, behind an SDK's registration habit: from protocol
/// 1.18 an SDK sends a `capability_manifest` that agrees with its flat
/// capabilities, so one is added where a test registration omits it.
/// Tests of the manifest rules use `published_schemas::checked` around
/// `durable_workflow_server::runtime::router`. Every exchange is checked
/// against the published specs, after the manifest is added.
fn router(runtime: Runtime) -> Router {
    published_schemas::checked(durable_workflow_server::runtime::router(runtime.clone()))
        .layer(axum::middleware::from_fn(sdk_capability_manifest))
        .layer(axum::middleware::from_fn_with_state(runtime, registration_token))
}

/// Adds the worker's current registration token to a request that names its
/// worker, as an SDK does. A test that sends its own token keeps it, and
/// `null` stands for a request without one.
async fn registration_token(
    axum::extract::State(runtime): axum::extract::State<Runtime>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();
    let lease_request = (request.method() == "POST" || path.starts_with("/api/worker/sessions/"))
        && path.starts_with("/api/worker/") && path != "/api/worker/register" && !path.ends_with("/poll");
    let json = request.headers().get("content-type").is_some_and(|kind| kind == "application/json");
    // A streamed body is a test of how the Server reads it.
    if !lease_request || !json || axum::body::HttpBody::size_hint(request.body()).exact().is_none() {
        return next.run(request).await;
    }
    let namespace = request.headers().get("x-namespace").and_then(|name| name.to_str().ok()).unwrap_or("default").to_owned();
    let (mut parts, body) = request.into_parts();
    let mut bytes = to_bytes(body, usize::MAX).await.unwrap().to_vec();
    if let Ok(Value::Object(mut fields)) = serde_json::from_slice::<Value>(&bytes) {
        match fields.get("registration_token") {
            Some(Value::Null) => {
                fields.remove("registration_token");
                bytes = Value::Object(fields).to_string().into_bytes();
            }
            Some(_) => {}
            // The rest of the body stays as the test wrote it.
            None => {
                let worker = fields.get("lease_owner").or(fields.get("worker_id")).and_then(Value::as_str);
                if let Some(worker) = worker
                    && let Ok(Some(token)) = runtime.current_registration_token(&namespace, worker).await
                {
                    bytes.truncate(bytes.iter().rposition(|byte| *byte == b'}').unwrap());
                    bytes.extend(format!(r#","registration_token":"{token}"}}"#).into_bytes());
                }
            }
        }
        parts.headers.remove("content-length");
    }
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

async fn sdk_capability_manifest(request: Request<Body>, next: axum::middleware::Next) -> axum::response::Response {
    if request.uri().path() != "/api/worker/register" {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    let bytes = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(mut fields)) if !fields.contains_key("capability_manifest") => {
            let flags = fields.get("capabilities").cloned().unwrap_or(Value::Null);
            let advertised = |capability: &str| flags.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == capability));
            let manifest: serde_json::Map<String, Value> = ["local_activities", "worker_sessions", "sticky_execution"]
                .into_iter()
                .map(|capability| {
                    (capability.to_owned(), json!({"supported": advertised(capability), "minimum_protocol_version": "1.18"}))
                })
                .collect();
            fields.insert("capability_manifest".into(), Value::Object(manifest));
            Value::Object(fields).to_string().into_bytes()
        }
        _ => bytes.to_vec(),
    };
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

/// Compression wraps the capabilities digest layer: a worker that sends both
/// `Accept-Encoding: gzip` and the digest gets the digest in place of the
/// capabilities, and that smaller body gzip-encoded.
#[tokio::test]
async fn the_capabilities_digest_is_applied_inside_gzip_compression() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!(["echo"])).await;
    let poll = |kind: &'static str, digest: String| {
        let app = app.clone();
        async move {
            let request = Request::builder()
                .method("POST")
                .uri(format!("/api/worker/{kind}-tasks/poll"))
                .header("authorization", "Bearer test-token")
                .header("content-type", "application/json")
                .header("x-namespace", "default")
                .header("x-durable-workflow-protocol-version", "1.20")
                .header("accept-encoding", "gzip")
                .header("x-durable-workflow-server-capabilities-digest", digest)
                .body(Body::from(json!({"worker_id":"worker","task_queue":"test","timeout_seconds":0}).to_string()))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let headers = response.headers().clone();
            let encoded = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap().to_vec();
            (headers, encoded)
        }
    };
    let gunzip = |encoded: &[u8]| -> Value {
        assert_eq!(&encoded[..2], &[0x1f, 0x8b], "gzip member");
        serde_json::from_slice(&miniz_oxide::inflate::decompress_to_vec(&encoded[10..encoded.len() - 8]).unwrap()).unwrap()
    };

    let (headers, first) = poll("activity", "none".into()).await;
    assert_eq!(headers["content-encoding"], "gzip");
    let digest = headers["x-durable-workflow-server-capabilities-digest"].to_str().unwrap().to_owned();
    let tagged = gunzip(&first);
    assert_eq!(tagged["server_capabilities"]["digest"], json!(digest), "{tagged}");
    assert_eq!(tagged["server_capabilities"]["activity_lease_renewal"], json!(true));

    // A leased workflow task stays over the 1024-byte compression threshold
    // once its capabilities are elided, so both layers apply to one answer.
    start(&app, "digest-and-gzip").await;
    let (headers, second) = poll("workflow", digest.clone()).await;
    assert_eq!(headers["content-encoding"], "gzip");
    let elided = gunzip(&second);
    assert_eq!(elided["server_capabilities"], json!(digest), "{elided}");
    assert_eq!(elided["poll_status"], json!("leased"), "{elided}");
    assert_eq!(elided["task"]["workflow_id"], json!("digest-and-gzip"));
    assert!(!String::from_utf8_lossy(&miniz_oxide::inflate::decompress_to_vec(&second[10..second.len() - 8]).unwrap())
        .contains("supported_workflow_task_commands"));
}
