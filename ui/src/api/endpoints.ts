import { type ApiClient, type RequestOptions, newRequestId, seg } from './client';
import type {
  ActivityDispatchState,
  ActivityResult,
  BulkRepairRequest,
  BulkRepairResponse,
  ClusterInfo,
  CommandResponse,
  DashboardResponse,
  Json,
  NamespaceList,
  RunActivities,
  RunDebug,
  RunObservation,
  ScheduleDescribe,
  ScheduleHistory,
  ScheduleList,
  SearchAttributes,
  ServiceCatalogPage,
  StreamList,
  SystemHealth,
  TaskQueueList,
  UpdateRecord,
  VersionUsagePage,
  WorkerList,
  WorkflowDescribe,
  WorkflowHistoryPage,
  WorkflowList,
  WorkflowRuns,
} from './types';

/**
 * Typed calls for every Server route the UI uses. Every list call sends a
 * bounded page size; none of them asks for an unbounded list.
 */

export const PAGE_SIZE = {
  workflows: 50,
  workers: 50,
  taskQueues: 50,
  schedules: 50,
  scheduleHistory: 100,
  history: 500,
  runs: 100,
  activities: 100,
  serviceCatalog: 25,
  versionUsage: 50,
  observationHistory: 50,
  streamItems: 50,
} as const;

/** The Server's maximum for each bounded list, used to clamp preferences. */
export const PAGE_SIZE_MAX = {
  workflows: 200,
  workers: 100,
  schedules: 200,
  history: 1000,
  serviceCatalog: 100,
  versionUsage: 200,
} as const;

export function clampPageSize(value: number, max: number): number {
  if (!Number.isFinite(value)) return 1;
  return Math.min(max, Math.max(1, Math.floor(value)));
}

function runPath(workflowId: string, runId?: string | null): string {
  return runId ? `/workflows/${seg(workflowId)}/runs/${seg(runId)}` : `/workflows/${seg(workflowId)}`;
}

export interface WorkflowListQuery {
  status?: string | null;
  workflow_type?: string | null;
  query?: string | null;
  task_attention?: boolean;
  page_size?: number;
  next_page_token?: string | null;
}

export function createApi(client: ApiClient) {
  return {
    client,

    clusterInfo: (options?: RequestOptions) => client.get<ClusterInfo>('/cluster/info', undefined, options),
    health: (options?: RequestOptions) => client.get<{ status: string }>('/health', undefined, options),
    ready: (options?: RequestOptions) => client.get<{ status: string }>('/ready', undefined, options),
    namespaces: (options?: RequestOptions) => client.get<NamespaceList>('/namespaces', undefined, options),
    searchAttributes: (options?: RequestOptions) => client.get<SearchAttributes>('/search-attributes', undefined, options),

    workflows: (query: WorkflowListQuery, options?: RequestOptions) =>
      client.get<WorkflowList>(
        '/workflows',
        {
          status: query.status,
          workflow_type: query.workflow_type,
          query: query.query,
          task_attention: query.task_attention ? 'true' : null,
          page_size: clampPageSize(query.page_size ?? PAGE_SIZE.workflows, PAGE_SIZE_MAX.workflows),
          next_page_token: query.next_page_token,
          // `{value, exact, limit}` for every run the filters select; the
          // Server stops counting at `limit`.
          count: 'bounded',
        },
        options,
      ),

    describe: (workflowId: string, runId?: string | null, options?: RequestOptions) =>
      client.get<WorkflowDescribe>(runPath(workflowId, runId), undefined, options),

    observation: (workflowId: string, runId?: string | null, options?: RequestOptions) =>
      client.get<RunObservation>(`${runPath(workflowId, runId)}/observation`, {
        history_page_size: PAGE_SIZE.observationHistory,
      }, options),

    runs: (workflowId: string, pageToken?: string | null, options?: RequestOptions) =>
      client.get<WorkflowRuns>(`/workflows/${seg(workflowId)}/runs`, {
        page_size: PAGE_SIZE.runs,
        order: 'desc',
        next_page_token: pageToken,
      }, options),

    history: (
      workflowId: string,
      runId: string,
      pageToken?: string | null,
      options?: RequestOptions,
    ) =>
      client.get<WorkflowHistoryPage>(`${runPath(workflowId, runId)}/history`, {
        page_size: PAGE_SIZE.history,
        next_page_token: pageToken,
      }, options),

    historyExportUrl: (workflowId: string, runId: string) =>
      client.apiUrl(`${runPath(workflowId, runId)}/history/export`, { download: 1 }),

    debug: (workflowId: string, runId: string, options?: RequestOptions) =>
      client.get<RunDebug>(`${runPath(workflowId, runId)}/debug`, undefined, options),

    activities: (workflowId: string, runId: string, pageToken?: string | null, options?: RequestOptions) =>
      client.get<RunActivities>(`${runPath(workflowId, runId)}/activities`, {
        page_size: PAGE_SIZE.activities,
        next_page_token: pageToken,
      }, options),

    activityResult: (workflowId: string, runId: string, activityId: string, options?: RequestOptions) =>
      client.get<ActivityResult>(`${runPath(workflowId, runId)}/activities/${seg(activityId)}/result`, {
        preview: 1,
      }, options),

    update: (workflowId: string, updateId: string, options?: RequestOptions) =>
      client.get<UpdateRecord>(`/workflows/${seg(workflowId)}/updates/${seg(updateId)}`, undefined, options),

    streams: (workflowId: string, runId: string, options?: RequestOptions) =>
      client.get<StreamList>(`${runPath(workflowId, runId)}/streams`, undefined, options),

    streamItems: (workflowId: string, runId: string, name: string, from = 0, options?: RequestOptions) =>
      client.get<Record<string, Json>>(`${runPath(workflowId, runId)}/streams/${seg(name)}/items`, {
        from,
        max_items: PAGE_SIZE.streamItems,
      }, options),

    messageStreams: (workflowId: string, options?: RequestOptions) =>
      client.get<StreamList>(`/workflows/${seg(workflowId)}/message-streams`, undefined, options),

    messageStream: (workflowId: string, name: string, options?: RequestOptions) =>
      client.get<Record<string, Json>>(`/workflows/${seg(workflowId)}/message-streams/${seg(name)}`, undefined, options),

    query: (workflowId: string, runId: string | null, name: string, input: Json[]) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/query/${seg(name)}`, { input }),

    signal: (workflowId: string, runId: string | null, name: string, input: Json[], requestId: string) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/signal/${seg(name)}`, {
        input,
        request_id: requestId,
      }),

    updateWorkflow: (
      workflowId: string,
      runId: string | null,
      name: string,
      body: { input: Json[]; wait_for: 'accepted' | 'completed'; wait_timeout_seconds?: number | null; request_id: string },
    ) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/update/${seg(name)}`, body, {
        // The Server holds the request for the update wait; add headroom.
        timeoutMs: ((body.wait_timeout_seconds ?? 10) + 15) * 1000,
      }),

    cancel: (workflowId: string, runId: string | null, reason: string | null) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/cancel`, withoutEmpty({ reason })),

    terminate: (workflowId: string, runId: string | null, reason: string | null) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/terminate`, withoutEmpty({ reason })),

    repair: (workflowId: string, runId: string | null, options?: { wake?: boolean }) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/repair`, options?.wake ? { wake: true } : {}),

    bulkRepair: (body: BulkRepairRequest) =>
      client.post<BulkRepairResponse>('/workflows/repair', body),

    archive: (workflowId: string, runId: string | null, reason: string | null) =>
      client.post<CommandResponse>(`${runPath(workflowId, runId)}/archive`, withoutEmpty({ reason })),

    /** One request ID per confirmation, so a repeated click cannot start two runs. */
    redrive: (workflowId: string, failedRunId: string, requestId: string = newRequestId()) =>
      client.post<CommandResponse>(`/workflows/${seg(workflowId)}/runs/${seg(failedRunId)}/redrive`, {
        request_id: requestId,
      }),

    systemHealth: (options?: RequestOptions) => client.get<SystemHealth>('/system/health', undefined, options),

    dashboard: (workflowTypes: string[], options?: RequestOptions) =>
      workflowTypes.length > 0
        ? client.get<DashboardResponse>('/system/operator-dashboard/bounded/workflow-types', {
            workflow_types: JSON.stringify(workflowTypes),
          }, options)
        : client.get<DashboardResponse>('/system/operator-dashboard/bounded', undefined, options),

    workers: (
      query: { status?: string | null; task_queue?: string | null; next_page_token?: string | null },
      options?: RequestOptions,
    ) =>
      client.get<WorkerList>('/workers', {
        status: query.status,
        task_queue: query.task_queue,
        page_size: PAGE_SIZE.workers,
        next_page_token: query.next_page_token,
      }, options),

    taskQueues: (pageToken?: string | null, options?: RequestOptions) =>
      client.get<TaskQueueList>('/task-queues', {
        page_size: PAGE_SIZE.taskQueues,
        next_page_token: pageToken,
      }, options),

    activityDispatch: (queue: string, options?: RequestOptions) =>
      client.get<ActivityDispatchState>(`/task-queues/${seg(queue)}/activity-dispatch`, undefined, options),

    pauseActivityDispatch: (queue: string, reason: string | null) =>
      client.post<ActivityDispatchState>(`/task-queues/${seg(queue)}/activity-dispatch/pause`, withoutEmpty({ reason })),

    resumeActivityDispatch: (queue: string) =>
      client.post<ActivityDispatchState>(`/task-queues/${seg(queue)}/activity-dispatch/resume`, {}),

    schedules: (
      query: { status?: string | null; workflow_type?: string | null; query?: string | null; next_page_token?: string | null },
      options?: RequestOptions,
    ) =>
      client.get<ScheduleList>('/schedules', {
        status: query.status,
        workflow_type: query.workflow_type,
        query: query.query,
        page_size: PAGE_SIZE.schedules,
        next_page_token: query.next_page_token,
      }, options),

    schedule: (id: string, options?: RequestOptions) =>
      client.get<ScheduleDescribe>(`/schedules/${seg(id)}`, undefined, options),

    scheduleHistory: (id: string, afterSequence?: number | null, options?: RequestOptions) =>
      client.get<ScheduleHistory>(`/schedules/${seg(id)}/history`, {
        limit: PAGE_SIZE.scheduleHistory,
        after_sequence: afterSequence,
      }, options),

    pauseSchedule: (id: string, note: string | null) =>
      client.post<CommandResponse>(`/schedules/${seg(id)}/pause`, withoutEmpty({ note })),

    resumeSchedule: (id: string, note: string | null) =>
      client.post<CommandResponse>(`/schedules/${seg(id)}/resume`, withoutEmpty({ note })),

    triggerSchedule: (id: string, overlapPolicy: string | null) =>
      client.post<CommandResponse>(`/schedules/${seg(id)}/trigger`, withoutEmpty({ overlap_policy: overlapPolicy })),

    backfillSchedule: (id: string, startTime: string, endTime: string, overlapPolicy: string | null) =>
      client.post<CommandResponse>(`/schedules/${seg(id)}/backfill`, withoutEmpty({
        start_time: startTime,
        end_time: endTime,
        overlap_policy: overlapPolicy,
      })),

    deleteSchedule: (id: string) => client.delete<CommandResponse>(`/schedules/${seg(id)}`),

    serviceCatalog: (
      catalog: ServiceCatalogName,
      page: number,
      filters: Record<string, string | null>,
      options?: RequestOptions,
    ) =>
      client.get<ServiceCatalogPage>(`/service-catalog/${catalog}`, {
        ...filters,
        page: Math.max(1, Math.floor(page)),
        per_page: PAGE_SIZE.serviceCatalog,
      }, options),

    serviceCatalogItem: (catalog: ServiceCatalogName, id: string, options?: RequestOptions) =>
      // The catalog refuses unknown query keys, so `preview` (gap G10) is not
      // sent until the Server accepts it; a `result_preview` is shown if present.
      client.get<Record<string, Json>>(`/service-catalog/${catalog}/${seg(id)}`, undefined, options),

    versionUsage: (
      query: { workflow_type: string; change_id: string; min_version: number; state: string | null; cursor: string | null },
      options?: RequestOptions,
    ) =>
      client.get<VersionUsagePage>('/workflow-version-usage', {
        workflow_type: query.workflow_type,
        change_id: query.change_id,
        min_version: query.min_version,
        state: query.state,
        limit: PAGE_SIZE.versionUsage,
        cursor: query.cursor,
      }, options),
  };
}

export type ServiceCatalogName = 'endpoints' | 'services' | 'operations' | 'calls';
export type Api = ReturnType<typeof createApi>;

function withoutEmpty(body: Record<string, string | null | undefined>): Record<string, string> {
  const result: Record<string, string> = {};
  for (const [key, value] of Object.entries(body)) {
    if (typeof value === 'string' && value.trim() !== '') result[key] = value;
  }
  return result;
}
