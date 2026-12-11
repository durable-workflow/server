import type { IncomingMessage, ServerResponse } from 'node:http';
import { randomBytes, timingSafeEqual } from 'node:crypto';
import type { Plugin, ProxyOptions } from 'vite';

/**
 * Development-only wiring for `npm run dev`. Nothing here reaches the build.
 *
 * Default: proxy `{base}/session` and `{base}/api/*` to a local Server that
 * serves the Waterline session endpoints.
 *
 * Bridge mode (`DW_WATERLINE_DEV_TOKEN` set): for a Server without the session
 * endpoints yet, this dev server answers `{base}/session` itself, checks the
 * pasted token against `DW_WATERLINE_DEV_TOKEN`, sets an HttpOnly cookie and
 * requires the CSRF header, then forwards `{base}/api/*` to `/api/*` with the
 * token as a bearer header added here in Node. The browser never holds the
 * token after sign-in, just as with the real Server.
 */
export interface DevServerOptions {
  basePath: string;
  serverUrl: string;
  devToken: string | undefined;
}

const COOKIE = 'dw_waterline_dev_session';

export function waterlineDevServer(options: DevServerOptions): Plugin {
  let end = options.basePath.length;
  while (end > 0 && options.basePath[end - 1] === '/') end -= 1;
  const root = options.basePath.slice(0, end);
  const sessions = new Map<string, { csrf: string; createdAt: string }>();

  const proxy: Record<string, ProxyOptions> = options.devToken
    ? {
        [`${root}/api`]: {
          target: options.serverUrl,
          changeOrigin: true,
          rewrite: (path) => path.slice(root.length),
          configure: (server) => {
            server.on('proxyReq', (request) => {
              request.removeHeader('cookie');
              request.removeHeader(CSRF_HEADER_LOWER);
              request.setHeader('Authorization', `Bearer ${options.devToken}`);
            });
          },
        },
      }
    : {
        [`${root}/session`]: { target: options.serverUrl, changeOrigin: false },
        [`${root}/api`]: { target: options.serverUrl, changeOrigin: false },
      };

  function sessionId(request: IncomingMessage): string | null {
    const cookies = request.headers.cookie ?? '';
    for (const part of cookies.split(';')) {
      const [name, ...value] = part.trim().split('=');
      if (name === COOKIE) {
        const id = value.join('=');
        return sessions.has(id) ? id : null;
      }
    }
    return null;
  }

  function document(id: string) {
    const session = sessions.get(id)!;
    return {
      principal: { subject: 'dev-bridge', roles: ['admin'], tenant: null, method: 'token' },
      session: {
        created_at: session.createdAt,
        expires_at: new Date(Date.now() + 8 * 3600_000).toISOString(),
        idle_expires_at: new Date(Date.now() + 1800_000).toISOString(),
        idle_timeout_seconds: 1800,
        access: 'write',
      },
      csrf_token: session.csrf,
      namespace: { current: 'default', fixed: false },
      capabilities: Object.fromEntries(
        [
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
        ].map((name) => [name, true]),
      ),
      server: { version: 'dev-bridge', build: 'development' },
      ui: {
        base_path: root,
        api_base_path: `${root}/api`,
        csrf_header: 'X-DW-CSRF-Token',
        environment: { name: 'development bridge', color: 'purple' },
      },
    };
  }

  function json(response: ServerResponse, status: number, body?: unknown, headers: Record<string, string> = {}): void {
    response.statusCode = status;
    for (const [name, value] of Object.entries(headers)) response.setHeader(name, value);
    if (body === undefined) {
      response.end();
      return;
    }
    response.setHeader('Content-Type', 'application/json');
    response.end(JSON.stringify(body));
  }

  async function readJson(request: IncomingMessage): Promise<Record<string, unknown>> {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk as Buffer);
    try {
      return JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') as Record<string, unknown>;
    } catch {
      return {};
    }
  }

  function sameToken(presented: unknown): boolean {
    if (typeof presented !== 'string' || !options.devToken) return false;
    const left = Buffer.from(presented);
    const right = Buffer.from(options.devToken);
    return left.length === right.length && timingSafeEqual(left, right);
  }

  return {
    name: 'waterline-dev-server',
    apply: 'serve',
    config: () => ({ server: { proxy } }),
    transformIndexHtml: (html) => html.replace('name="dw-waterline-base" content="./"', `name="dw-waterline-base" content="${root}/"`),
    configureServer(server) {
      if (!options.devToken) return;
      server.middlewares.use(async (request, response, next) => {
        const url = request.url ?? '';
        if (url === `${root}/session` || url.startsWith(`${root}/session?`)) {
          const id = sessionId(request);
          if (request.method === 'GET') {
            if (!id) return json(response, 401, { reason: 'session_required', message: 'Sign in to continue.' });
            return json(response, 200, document(id));
          }
          if (request.method === 'POST') {
            const body = await readJson(request);
            if (!sameToken(body.token)) return json(response, 401, { reason: 'unauthorized', message: 'Unauthorized.' });
            const newId = randomBytes(32).toString('hex');
            sessions.set(newId, { csrf: randomBytes(32).toString('hex'), createdAt: new Date().toISOString() });
            return json(response, 201, document(newId), {
              'Set-Cookie': `${COOKIE}=${newId}; HttpOnly; SameSite=Strict; Path=${root}`,
            });
          }
          if (request.method === 'DELETE') {
            if (id) sessions.delete(id);
            return json(response, 204, undefined, { 'Set-Cookie': `${COOKIE}=; HttpOnly; SameSite=Strict; Path=${root}; Max-Age=0` });
          }
          return json(response, 405, { reason: 'method_not_allowed' });
        }
        if (url.startsWith(`${root}/api/`)) {
          const id = sessionId(request);
          if (!id) return json(response, 401, { reason: 'session_required', message: 'Sign in to continue.' });
          const method = request.method ?? 'GET';
          if (method !== 'GET' && method !== 'HEAD' && request.headers[CSRF_HEADER_LOWER] !== sessions.get(id)!.csrf) {
            return json(response, 403, { reason: 'csrf_token_mismatch', message: 'The CSRF token is missing or wrong.' });
          }
        }
        next();
      });
    },
  };
}

const CSRF_HEADER_LOWER = 'x-dw-csrf-token';
