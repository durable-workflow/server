/**
 * Session document shapes from the server#1691 inventory, gaps G1 to G4.
 * `GET {base}/session` returns `SessionDocument`; `POST {base}/session`
 * returns the same document. Keep every field the UI reads listed here so a
 * change in the Server contract is one edit.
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
    base_path: string;
    environment: { name: string; color: string } | null;
  };
}

export interface SignInRequest {
  token: string;
  namespace?: string;
  access?: 'read' | 'write';
}
