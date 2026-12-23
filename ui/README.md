# Waterline UI

Waterline is the Server's operator UI. It's a Vue 3 single-page app, written in TypeScript and built with Vite. It talks only to the Server's HTTP API:

- `{base}/session` signs in, reads the session and signs out.
- `{base}/api/*` reaches the Server's control-plane API through the browser session.

`{base}` is the path the Server serves Waterline at, for example `/waterline`.

The UI is English only. It has no translation layer.

This app ports the Laravel Waterline package's Vue UI from [durable-workflow/waterline](https://github.com/durable-workflow/waterline) (MIT) onto the Server's API.

## Commands

You need Node 22 or later. CI uses the version in `.node-version`.

```bash
npm ci --ignore-scripts   # install the locked dependencies; none needs an install script
npm run dev               # Vite dev server, proxying to a local Server
npm run build             # production build into dist/
npm run check             # typecheck, lint, license check, build, CSP scan, unit tests
npm test                  # unit tests only
```

`npm run check` runs these steps in order:

- `typecheck`: `vue-tsc` in strict mode, for the app and for the Node-side config and scripts.
- `lint`: ESLint with zero warnings allowed. The rules forbid `eval`, `new Function`, `innerHTML`, `v-html` and inline `style` bindings. Outside `src/lib/storage.ts`, they also forbid `localStorage`, `sessionStorage` and `indexedDB`.
- `check:licenses`: reads `package-lock.json`.
  - Every package that can ship must use MIT, ISC, BSD-2-Clause, BSD-3-Clause, Apache-2.0 or 0BSD.
  - Development-only tooling may also use BlueOak-1.0.0.
  - Two named development packages may use MPL-2.0: `axe-core` for the accessibility tests and `lightningcss` for Vite's CSS minifier. Neither one ships.
  - Every package must come from registry.npmjs.org and carry a sha512 integrity hash.
- `check:csp`: scans `dist/` for anything the Server's Content-Security-Policy would block, or that would reach another host. It also prints the bundle size.

### Docker

If Node isn't installed on your machine, run the same commands in the official image:

```bash
docker run --rm -it --name dw-waterline-ui -v "$PWD":/ui -w /ui -p 5173:5173 node:22 \
  sh -c 'npm ci --ignore-scripts && npm run dev -- --host 0.0.0.0'
```

## Develop against a local Server

`npm run dev` serves the app at `http://localhost:5173/waterline/`. It proxies `/waterline/session` and `/waterline/api/*` to the Server, so the browser sees one origin, just as it does in production.

| Variable | Default | Meaning |
| --- | --- | --- |
| `DW_SERVER_URL` | `http://127.0.0.1:8080` | The Server to proxy to. |
| `DW_WATERLINE_PATH` | `waterline` | The base path to serve the app at. |
| `DW_WATERLINE_DEV_TOKEN` | unset | Turns on bridge mode for a Server without session endpoints. |

**Bridge mode** is for Servers that don't have the session endpoints yet. Set `DW_WATERLINE_DEV_TOKEN` to a Server token (for example `dev-token` for the local Compose stack). Then the dev server answers `{base}/session` itself:

- It checks the token you type at sign-in against `DW_WATERLINE_DEV_TOKEN`.
- It sets an HttpOnly, SameSite=Strict cookie and requires the CSRF header on mutations.
- It forwards API calls with `Authorization: Bearer <token>`, added in Node. The token never reaches the browser.

Bridge mode runs only in the dev server. It isn't part of the build.

```bash
DW_WATERLINE_DEV_TOKEN=dev-token npm run dev
```

## How the Server serves the build

`npm run build` writes static files to `dist/`. The Server embeds them when it is built with `DW_WATERLINE_UI_DIST=ui/dist` (see "Operator UI (Waterline)" in `docs/server-reference.md`); `Dockerfile.native` does that for every image. Asset URLs are relative, so the Server can mount the build at any path. The Server serves it as follows.

1. **Base path.** The policy sets `base-uri 'none'`, so `<base href>` doesn't work. `index.html` carries `<meta name="dw-waterline-base" content="./">`, and its asset references start with `./`. Whenever the Server returns `index.html`, it replaces every `="./` with `="{base}/`. For example, `content="./"` becomes `content="/waterline/"` and `src="./assets/index-….js"` becomes `src="/waterline/assets/index-….js"`. The app reads its base from that meta tag at runtime. It accepts only a same-origin base.
2. **SPA routes.** The Server returns the rewritten `index.html` for `{base}/` and for every path under `{base}/` that isn't a file in `dist/`, `{base}/assets/*`, `{base}/session` or `{base}/api/*`. A name under `{base}/assets/` that the build doesn't have is `404`. Routes use history mode, for example `{base}/flows/instances/{id}/runs/{runId}`.
3. **Content-Security-Policy.** The build works under this policy, and `npm run check:csp` enforces it:

   ```text
   default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:;
   connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'
   ```

   The build has no inline scripts, inline styles or `style=` attributes. It doesn't use `eval`, loads no web fonts, calls no CDN and sends no telemetry. Charts are SVG with CSS classes, dialogs are native `<dialog>` elements, and the JSON viewer is a Vue component.
4. **Caching.** Files under `assets/` have content hashes in their names and can be cached as immutable. Serve `index.html` with `Cache-Control: no-store`.

## API contract the UI expects

The API client lives in `src/api/client.ts`, its endpoint wrappers in `src/api/endpoints.ts`, and the session types in `src/api/session-types.ts`.

**Session.** The Server side is `src/runtime/waterline.rs`, documented under "Waterline sessions" in `docs/server-reference.md`.
- `POST {base}/session` with `{token, namespace?, access?: "read" | "write"}` returns 201, the session document and the session cookie. The UI words each refusal:
  - 401 `unauthorized` for a token the Server rejects.
  - 403 `role_not_permitted_for_ui` for a worker or metrics token, and 403 `namespace_not_permitted` for a namespace outside a tenant-bound credential.
  - 404 `namespace_not_found` for a namespace that isn't registered.
  - 400 `https_required` on a page opened over plain HTTP from another machine.
  - 429 `too_many_sign_in_attempts` or `too_many_sign_ins`, with `Retry-After`. The UI says how long to wait.
- Every request sends `X-DW-Page-Origin` with the page's origin. The Server gives a page on `http://localhost` a cookie that Safari keeps too.
- `GET {base}/session` returns the session document, or 401 `session_required` when there is no session.
- `DELETE {base}/session` with the CSRF header signs out and returns 204.
- Any session or API request can be refused with 400 `multiple_session_cookies` (clear the site's cookies) or 400 `authorization_header_not_accepted` (something added a bearer token), or 403 `cross_site_request`.
- The session document has these fields: `principal {subject, roles, tenant, method}`, `session {created_at, expires_at, idle_expires_at, idle_timeout_seconds, access}`, `csrf_token`, `namespace {current, fixed}`, `capabilities`, `server {version, build}` and `ui {base_path, api_base_path, csrf_header, environment: {name, color} | null}`. The UI sends the CSRF token in the header `ui.csrf_header` names.
- The capability names are `read_workflows`, `query`, `write_workflows`, `read_system_health`, `read_dashboard`, `read_workers`, `manage_schedules`, `pause_activity_dispatch`, `read_service_catalog`, `read_version_usage` and `admin`. The UI hides every control the session can't use. The Server still authorizes every request.

**Requests**
- Every request uses `credentials: "same-origin"`. The UI never stores the token in localStorage, sessionStorage, IndexedDB or a script-readable cookie. The sign-in form posts the token once and clears the field.
- Every `POST`, `PUT` and `DELETE`, except the sign-in POST, sends `X-DW-CSRF-Token`. If the Server answers 403 with `reason: "csrf_token_mismatch"`, the UI reads the session again and retries the request once.
- A 401 from any other request returns the UI to sign-in. After sign-in, the UI goes back to the page the operator was on.
- Every `{base}/api/*` request sends `X-Durable-Workflow-Control-Plane-Version: 2` and `X-Namespace`.

**Bounded lists.** Every list is fetched with a bounded page size and paged with the Server's cursor, or with page numbers for the service catalog. That includes:
- `GET /api/task-queues?page_size&next_page_token`
- `GET /api/workflows/{id}/runs?page_size&order=desc&next_page_token`
- `GET /api/workflows/{id}/runs/{runId}/activities?page_size&next_page_token`

Workflow lists send `count=bounded`. The Server answers `count: {value, exact, limit}`, and the UI says "At least {limit} runs match" when `exact` is false.

**Parameters the Server may not honor yet.** The UI degrades gracefully when the Server ignores them:
- `activities/{a}/result?preview=1` returns `result_preview`, `result_preview_truncated` and `result_preview_unavailable_reason` (gap G10).
- `history/export?download=1`

## Accessibility

- The page has landmarks, a skip link and labelled controls, and the focus outline is always visible.
- Tables are keyboard-scrollable regions.
- Tabs follow the ARIA tabs pattern with arrow keys, Home and End.
- Dialogs trap focus, close on Escape and return focus to the control that opened them.
- Status changes are announced through an `aria-live` region.
- Charts are readable with the arrow keys, announce the selected point and always offer a data table.
- The unit tests run axe-core on the shell, the sign-in page, dialogs and charts. Color contrast needs real layout, so a browser test should check it.

Controls carry stable roles and accessible names, so later Playwright tests can select them by role and label.

## Layout

```text
src/api/         API client, endpoint wrappers, response and session types
src/lib/         base path, session store, preferences, formatting, visibility query builder
src/components/  shared UI: dialog, JSON tree, charts, tables, tabs, pager
src/pages/       one component per route
src/run/         run detail panels and the pure helpers behind them
dev/server.ts    Vite dev-server plugin: proxy and bridge mode
scripts/         license and CSP checks
tests/           Vitest unit and component tests
```
