/**
 * Response shapes for the existing Server routes the UI reads, from
 * `docs/server-reference.md` and `src/runtime` on the Server. Only fields the
 * UI reads are typed; other fields stay reachable through `JsonObject` and are
 * shown in the JSON tree where the UI offers raw details.
 */

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
export type JsonObject = { [key: string]: Json };

export type StatusBucket = 'running' | 'completed' | 'failed' | 'cancelled' | 'terminated';
export const STATUS_BUCKETS: readonly StatusBucket[] = ['running', 'completed', 'failed', 'cancelled', 'terminated'];

export interface Principal {
  type?: string | null;
  id?: string | null;
  label?: string | null;
}

export interface TaskAttention {
  [key: string]: Json | undefined;
  reason?: string;
  workflow_task_id?: string;
  consecutive?: number | null;
  // workflow_replay_blocked, task_hand_out_failed
  message?: string | null;
  blocked_since?: string | null;
  next_try_at?: string | null;
  next_step?: string;
}

export interface WorkflowListItem {
  workflow_id: string;
  run_id: string;
  workflow_type: string;
  business_key: string | null;
  status: string;
  status_bucket: string;
  task_queue: string | null;
  is_terminal: boolean;
  compatibility: string | null;
  compatibility_status?: string | null;
  started_at: string | null;
  closed_at: string | null;
  search_attributes?: Json;
  task_attention?: TaskAttention | null;
}

export interface WorkflowList {
  workflow_count: number;
  workflows: WorkflowListItem[];
  next_page_token: string | null;
  /** G15, optional bounded count. */
  count?: { value: number; exact: boolean; limit: number } | null;
}

export interface RunActions {
  can_signal?: boolean;
  can_query?: boolean;
  can_update?: boolean;
  can_cancel?: boolean;
  can_terminate?: boolean;
  can_repair?: boolean;
  can_archive?: boolean;
  can_redrive?: boolean;
  redrive_blocked_reason?: string | null;
  [key: string]: unknown;
}

export interface CommandRecord {
  id: string;
  sequence: number;
  type: string;
  target_scope?: string | null;
  source?: string | null;
  status?: string | null;
  outcome?: string | null;
  rejection_reason?: string | null;
  request_id?: string | null;
  signal_name?: string | null;
  update_name?: string | null;
  accepted_at?: string | null;
  applied_at?: string | null;
  rejected_at?: string | null;
  principal?: Principal | null;
  principal_label?: string | null;
  caller_label?: string | null;
  auth_method?: string | null;
  request_method?: string | null;
  request_path?: string | null;
  [key: string]: unknown;
}

export interface UpdateRecord {
  id?: string;
  update_id?: string;
  update_name?: string | null;
  name?: string | null;
  status?: string | null;
  update_status?: string | null;
  request_id?: string | null;
  accepted_at?: string | null;
  applied_at?: string | null;
  closed_at?: string | null;
  result?: Json;
  failure?: Json;
  [key: string]: unknown;
}

export interface FailureRecord {
  id?: string;
  message?: string | null;
  exception_type?: string | null;
  exception_class?: string | null;
  failure_category?: string | null;
  source_kind?: string | null;
  source_id?: string | null;
  created_at?: string | null;
  recorded_at?: string | null;
  exception_payload?: Json;
  [key: string]: unknown;
}

export interface WorkflowDescribe {
  workflow_id: string;
  run_id: string;
  workflow_type: string;
  namespace: string;
  task_queue: string | null;
  status: string;
  status_bucket: string;
  is_current_run: boolean;
  run_count?: number;
  run_number?: number;
  is_terminal: boolean;
  closed_reason?: string | null;
  /** The reason given for cancelling or terminating the run. */
  stop_reason?: string | null;
  /** The error that ended a cancelled run's cleanup. */
  cleanup_failure?: { type: string | null; message: string; activity_type?: string } | null;
  /** How many steps a cancelled run recorded after its workflow got the cancellation. */
  cleanup_steps?: number;
  /** Only an open run that was asked to stop has it. */
  cancellation_request?: { requested_at: string | null; cleanup_deadline_at: string | null; delivered_at: string | null } | null;
  continued_from_run_id?: string | null;
  payload_codec?: string | null;
  input?: Json;
  output?: Json;
  memo?: Json;
  started_at: string | null;
  closed_at: string | null;
  execution_deadline_at?: string | null;
  run_deadline_at?: string | null;
  business_key?: string | null;
  compatibility?: string | null;
  compatibility_status?: string | null;
  definition_routing?: JsonObject | null;
  payload_previews?: { input_omitted?: boolean; output_omitted?: boolean; max_encoded_bytes?: number } | null;
  last_progress_at?: string | null;
  wait_kind?: string | null;
  wait_reason?: string | null;
  task_attention?: TaskAttention | null;
  search_attributes?: Json;
  actions?: RunActions;
  commands?: CommandRecord[];
  updates?: UpdateRecord[];
  error?: string | null;
  failure?: JsonObject | null;
  exception?: JsonObject | null;
  failures?: FailureRecord[];
  history_budget_pressure?: string | null;
  continue_as_new_recommended?: boolean | null;
  archived_at?: string | null;
  details_pruned_at?: string | null;
  [key: string]: unknown;
}

export interface WaitRecord {
  id?: string;
  kind?: string | null;
  wait_kind?: string | null;
  status?: string | null;
  summary?: string | null;
  reason?: string | null;
  target_name?: string | null;
  signal_name?: string | null;
  condition_key?: string | null;
  opened_at?: string | null;
  started_at?: string | null;
  deadline_at?: string | null;
  dependency_id?: string | null;
  task_status?: string | null;
  attempt_number?: number | null;
  last_failure?: AttemptFailure | null;
  [key: string]: unknown;
}

/** The last failed attempt of an activity that is still open. */
export interface AttemptFailure {
  attempt?: number;
  /** `failure`, `timeout` or `worker_lost`. */
  kind?: string;
  type?: string | null;
  message?: string | null;
  at?: string | null;
  /** Only while the activity waits for its next attempt. */
  next_attempt_at?: string | null;
}

export interface Relationship {
  [key: string]: Json;
}

export interface CommandContract {
  queries?: string[];
  signals?: string[];
  updates?: string[];
  [key: string]: unknown;
}

export interface HistoryEvent {
  sequence: number;
  event_type: string;
  timestamp: string | null;
  principal?: Principal | null;
  payload?: Json;
}

export interface RunObservation {
  workflow_id: string;
  run_id: string;
  selected_run_id?: string;
  current_run_id?: string | null;
  is_current_run?: boolean;
  status: string;
  closed_reason?: string | null;
  workflow_type: string;
  namespace: string;
  task_queue?: string | null;
  run_number?: number;
  started_at?: string | null;
  closed_at?: string | null;
  archived_at?: string | null;
  details_pruned_at?: string | null;
  read_mode?: string;
  observed_at?: string;
  liveness_state?: string | null;
  liveness_reason?: string | null;
  duration_ms?: number | null;
  exception_count?: number | null;
  history_event_count?: number | null;
  history_size_bytes?: number | null;
  continue_as_new_refusal?: JsonObject | null;
  task_attention?: TaskAttention | null;
  command_contract?: CommandContract;
  history?: { events?: HistoryEvent[]; next_page_token?: string | null; has_more?: boolean };
  parents?: { relationships?: Relationship[]; has_more?: boolean };
  children?: { relationships?: Relationship[]; has_more?: boolean };
  recent_failures?: { state?: string; failures?: FailureRecord[]; total_count?: number | null; has_more?: boolean };
  current_waits?: {
    state?: string;
    unavailable_reason?: string | null;
    waits?: WaitRecord[];
    total_count?: number | null;
    has_more?: boolean;
  };
  search_attributes?: Json;
  [key: string]: unknown;
}

export interface WorkflowHistoryPage {
  workflow_id: string;
  run_id: string;
  events: HistoryEvent[];
  next_page_token: string | null;
}

export interface RunSummary {
  run_id: string;
  run_number: number;
  workflow_type: string;
  status: string;
  status_bucket: string;
  is_terminal: boolean;
  is_current_run: boolean;
  task_queue: string | null;
  started_at: string | null;
  closed_at: string | null;
}

export interface WorkflowRuns {
  workflow_id: string;
  run_count: number;
  runs: RunSummary[];
  /** G12 cursor; absent on Servers without paged runs. */
  next_page_token?: string | null;
}

export interface Finding {
  code?: string;
  kind?: string;
  severity?: string;
  message?: string;
  summary?: string;
  [key: string]: unknown;
}

export interface RunDebug {
  workflow_id: string;
  run_id: string;
  diagnostic_status: string;
  execution?: JsonObject & {
    liveness_state?: string | null;
    liveness_reason?: string | null;
    repair_attention?: boolean;
    task_problem?: boolean;
  };
  pending_workflow_tasks?: JsonObject[];
  pending_activities?: JsonObject[];
  task_queue?: JsonObject;
  recent_failures?: FailureRecord[];
  latest_workflow_task_failure?: JsonObject | null;
  compatibility?: JsonObject;
  cancellation_cascade_supported?: boolean;
  cancellation_cascade?: JsonObject | null;
  definition_routing?: JsonObject;
  findings?: Finding[];
  waits?: WaitRecord[];
  timers?: JsonObject[];
  [key: string]: unknown;
}

export interface ActivityAttempt {
  id: string;
  attempt_number: number;
  status: string;
  failure_reason?: string | null;
  stop_reason?: string | null;
  lease_owner?: string | null;
  started_at?: string | null;
  last_heartbeat_at?: string | null;
  closed_at?: string | null;
  [key: string]: unknown;
}

export interface ActivityRecord {
  id: string;
  sequence: number;
  type: string;
  status: string;
  queue?: string | null;
  attempt_count?: number;
  retry_policy?: Json;
  last_heartbeat_at?: string | null;
  last_heartbeat_progress?: Json;
  started_at?: string | null;
  closed_at?: string | null;
  created_at?: string | null;
  local_activity?: boolean;
  attempts?: ActivityAttempt[];
  last_failure?: AttemptFailure | null;
  failure?: Json;
  [key: string]: unknown;
}

export interface RunActivities {
  workflow_id: string;
  run_id: string;
  activities: ActivityRecord[];
  /** G13 cursor; absent on Servers without paged activities. */
  next_page_token?: string | null;
}

/** G10 preview fields, absent on Servers without result previews. */
export interface ResultPreviewFields {
  result_preview?: Json;
  result_preview_truncated?: boolean;
  result_preview_unavailable_reason?: string | null;
  result_envelope?: Json;
}

export interface ActivityResult extends ResultPreviewFields {
  state?: string;
  available?: boolean;
  reason?: string | null;
  history_sequence?: number;
  [key: string]: unknown;
}

export interface StreamSummary {
  name?: string;
  stream?: string;
  item_count?: number;
  count?: number;
  [key: string]: unknown;
}

export interface StreamList {
  workflow_id: string;
  count: number;
  streams: StreamSummary[];
}

export interface CommandResponse {
  outcome?: string | null;
  run_id?: string | null;
  command_id?: string | null;
  reason?: string | null;
  message?: string | null;
  query_name?: string;
  result?: Json;
  update_id?: string | null;
  update_status?: string | null;
  wait_timed_out?: boolean;
  [key: string]: unknown;
}

export interface BulkRepairRequest {
  workflow_type?: string;
  task_queue?: string;
  blocked_after?: string;
  blocked_before?: string;
  wake?: boolean;
  dry_run?: boolean;
  limit?: number;
}

export interface BulkRepairRun {
  workflow_id: string;
  run_id: string;
  workflow_type: string;
  queue: string;
  blocked_since: string | null;
  outcome: string;
  command_id: string | null;
  reason: string | null;
  message: string | null;
}

export interface BulkRepairResponse {
  dry_run: boolean;
  wake: boolean;
  limit: number;
  matched: number;
  processed: number;
  repaired: number;
  not_needed: number;
  refused: number;
  remaining: number;
  runs: BulkRepairRun[];
}

export interface Namespace {
  name: string;
  description?: string | null;
  status?: string | null;
}

export interface NamespaceList {
  namespaces: Namespace[];
}

export interface SearchAttributes {
  system_attributes: Record<string, string>;
  custom_attributes: Array<{ name: string; type: string } | string> | Record<string, string>;
}

export interface ClusterInfo {
  version: string;
  implementation?: string;
  default_namespace?: string;
  capabilities?: Record<string, Json>;
  [key: string]: unknown;
}

export interface HealthCheck {
  name: string;
  status: string;
  category?: string;
  message?: string;
  data?: Json;
}

export interface SystemHealth {
  namespace: string;
  health: {
    generated_at?: string;
    status: string;
    healthy?: boolean;
    categories?: Record<string, { status: string; check_count?: number }>;
    operator_metrics?: JsonObject;
    checks?: HealthCheck[];
    routing_drains?: Json[];
  };
  [key: string]: unknown;
}

export interface Worker {
  worker_id: string;
  namespace: string;
  task_queue: string;
  runtime: string;
  /** Free text the worker registered. Untrusted: render it only as text. */
  runtime_detail?: string | null;
  sdk_version: string | null;
  build_id: string | null;
  status: string;
  last_heartbeat_at: string | null;
  registered_at: string | null;
  supported_workflow_types?: Json;
  supported_activity_types?: Json;
  max_concurrent_workflow_tasks?: number;
  max_concurrent_activity_tasks?: number;
  task_slots?: Record<string, number | null>;
  process_metrics?: Json;
  [key: string]: unknown;
}

export interface WorkerList {
  workers: Worker[];
  stale_after_seconds?: number;
  next_page_token: string | null;
}

export interface ActivityDispatchState {
  state: string;
  paused: boolean;
  reason: string | null;
  paused_at: string | null;
  paused_by?: Json;
  resumed_at?: string | null;
  [key: string]: unknown;
}

export interface TaskQueueView {
  name: string;
  stats?: {
    approximate_backlog_count?: number;
    approximate_backlog_age_seconds?: number | null;
    workflow_tasks?: JsonObject;
    activity_tasks?: JsonObject;
    pollers?: { active_count?: number; stale_count?: number; stale_after_seconds?: number };
    tasks_added_last_minute?: number;
    tasks_dispatched_last_minute?: number;
    type_coverage?: JsonObject;
    [key: string]: unknown;
  };
  repair?: JsonObject & { needs_attention?: boolean };
  admission?: JsonObject;
  activity_dispatch?: ActivityDispatchState;
  [key: string]: unknown;
}

export interface TaskQueueList {
  namespace: string;
  task_queues: TaskQueueView[];
  /** G11 cursor; absent on Servers without paged task queues. */
  next_page_token?: string | null;
}

export interface WorkflowTypeHealth {
  workflow_type: string;
  total_runs?: number;
  pass_rate?: number | null;
  median_duration_ms?: number | null;
  error_count?: number;
  status_breakdown?: Record<string, number>;
  [key: string]: unknown;
}

export interface DashboardPayload {
  flows?: number;
  flows_per_minute?: number;
  flows_past_hour?: number;
  exceptions_past_hour?: number;
  failed_flows_past_week?: number;
  max_wait_time_workflow?: JsonObject | null;
  max_duration_workflow?: JsonObject | null;
  max_exceptions_workflow?: JsonObject | null;
  fleet_overview?: JsonObject;
  workflow_type_health?: WorkflowTypeHealth[];
  needs_attention?: { total_alerts?: number; has_critical?: boolean; alerts?: DashboardAlert[] };
  fleet_trends_series?: { timestamps: Array<number | string>; completed: number[]; failed: number[] };
  workflow_scope?: JsonObject;
  time_windows?: JsonObject;
  operator_metrics?: JsonObject;
  [key: string]: unknown;
}

export interface DashboardAlert {
  type?: string;
  severity?: string;
  message?: string;
  count?: number;
  action?: string;
  [key: string]: unknown;
}

export interface DashboardResponse {
  namespace: string;
  dashboard: DashboardPayload;
}

export interface ScheduleListItem {
  schedule_id: string;
  workflow_type: string | null;
  status: string;
  paused: boolean;
  next_fire: string | null;
  last_fire: string | null;
  overlap_policy: string;
  note: string | null;
  fires_count?: number;
  created_at?: string | null;
  last_skip_reason?: string | null;
  last_skipped_at?: string | null;
  [key: string]: unknown;
}

export interface ScheduleList {
  schedules: ScheduleListItem[];
  schedule_count: number;
  next_page_token: string | null;
}

export interface ScheduleDescribe {
  schedule_id: string;
  namespace?: string | null;
  spec?: Json;
  action?: Json;
  overlap_policy: string;
  status: string;
  paused: boolean;
  note: string | null;
  info?: {
    next_fire?: string | null;
    last_fire?: string | null;
    fires_count?: number;
    failures_count?: number;
    recent_actions?: JsonObject[];
    buffered_actions?: JsonObject[];
    skipped_trigger_count?: number;
    last_skip_reason?: string | null;
    last_skipped_at?: string | null;
  };
  dispatch_summary?: JsonObject | null;
  memo?: Json;
  search_attributes?: Json;
  created_at?: string | null;
  updated_at?: string | null;
  paused_at?: string | null;
  jitter_seconds?: number;
  [key: string]: unknown;
}

export interface ScheduleHistoryEvent {
  id: string;
  sequence: number;
  event_type: string;
  payload?: Json;
  workflow_instance_id?: string | null;
  workflow_run_id?: string | null;
  recorded_at?: string | null;
}

export interface ScheduleHistory {
  schedule_id: string;
  events: ScheduleHistoryEvent[];
  next_cursor: number | null;
  has_more: boolean;
}

export interface ServiceCatalogPage {
  data: JsonObject[];
  current_page: number;
  per_page: number;
  total: number;
  last_page: number;
  [key: string]: unknown;
}

export interface VersionUsageRun {
  instance_id: string;
  run_id: string;
  status: string;
  state: 'legacy' | 'current' | 'unknown';
  recorded_version: number | null;
  unknown_reason: string | null;
}

export interface VersionUsagePage {
  schema_version: number;
  namespace: string;
  workflow_type: string;
  change_id: string;
  min_version: number;
  state: string | null;
  consistency: string;
  through_run_id: string | null;
  counts: { total: number; legacy: number; current: number; unknown: number };
  returned_count: number;
  runs: VersionUsageRun[];
  limit: number;
  has_more: boolean;
  next_cursor: string | null;
}
