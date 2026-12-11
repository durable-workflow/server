/**
 * The session document the Server returns from `GET {base}/session` and
 * `POST {base}/session` (`src/runtime/waterline.rs`, documented under
 * "Waterline sessions" in `docs/server-reference.md`). Keep every field the
 * UI reads listed here so a change in the Server contract is one edit.
 */

export type CapabilityName =
  | 'read_workflows'
  | 'query'
  | 'write_workflows'
  | 'read_system_health'
  | 'read_dashboard'
  | 'read_workers'
  | 'manage_schedules'
  | 'pause_activity_dispatch'
  | 'read_service_catalog'
  | 'read_version_usage'
  | 'admin';

export const CAPABILITY_NAMES: readonly CapabilityName[] = [
  'read_workflows',
  'query',
  'write_workflows',
  'read_system_health',
  'read_dashboard',
  'read_workers',
  'manage_schedules',
  'pause_activity_dispatch',
  'read_service_catalog',
  'read_version_usage',
  'admin',
];

export type EnvironmentColor = 'blue' | 'green' | 'orange' | 'purple' | 'red' | 'yellow' | 'neutral';

export const ENVIRONMENT_COLORS: readonly EnvironmentColor[] = [
  'blue',
  'green',
  'orange',
  'purple',
  'red',
  'yellow',
  'neutral',
];

export interface SessionPrincipal {
  subject: string;
  roles: string[];
  tenant: string | null;
  method: string;
}

export interface SessionTimes {
  created_at: string;
  expires_at: string;
  idle_expires_at: string;
  /** `DW_WATERLINE_SESSION_IDLE_SECONDS`: how long the session may go unused. */
  idle_timeout_seconds: number;
  access: 'read' | 'write';
}

export interface SessionDocument {
  principal: SessionPrincipal;
  session: SessionTimes;
  csrf_token: string;
  namespace: { current: string; fixed: boolean };
  capabilities: Partial<Record<CapabilityName, boolean>>;
  server: { version: string; build: string };
  ui: {
    /** The configured base path, without a trailing slash, such as `/waterline`. */
    base_path: string;
    /** `{base_path}/api`, the cookie-authenticated API mount. */
    api_base_path: string;
    /** The header that carries `csrf_token`, `X-DW-CSRF-Token`. */
    csrf_header: string;
    environment: { name: string; color: string } | null;
  };
}

export interface SignInRequest {
  token: string;
  namespace?: string;
  access?: 'read' | 'write';
}
