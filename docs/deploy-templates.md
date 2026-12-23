# Deploy to Render or DigitalOcean

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/durable-workflow/server)
[![Deploy to DigitalOcean](https://www.deploytodo.com/do-btn-blue.svg)](https://cloud.digitalocean.com/apps/new?repo=https://github.com/durable-workflow/server/tree/main)

Both templates run one native Server instance from the published image pinned
in [`Dockerfile.deploy`](../Dockerfile.deploy). The provider terminates HTTPS and
routes to port `8080`. Server initializes a new PostgreSQL database on first
start and keeps workflow state there across container replacements. Check
`/api/health` for liveness and `/api/ready` for database readiness. Use the
provider's HTTPS URL in your SDK clients and workers.

- **Render** provisions a paid web service and managed PostgreSQL instance.
  Read the generated `DW_AUTH_TOKEN` in the web service's **Environment** tab.
- **DigitalOcean App Platform** provisions a paid web service and a PostgreSQL
  dev database for evaluation. Set `DW_AUTH_TOKEN` under **Environment
  Variables** before deploying, using a random value such as the output of
  `openssl rand -hex 32`. Dev databases have [no built-in backup feature](https://docs.digitalocean.com/products/app-platform/support/#how-do-i-back-up-my-dev-database-on-app-platform).
  Before using it for production, [convert it to managed PostgreSQL](https://docs.digitalocean.com/products/app-platform/how-to/manage-databases/#upgrade-a-dev-database-to-a-managed-database)
  and confirm your app is a trusted source for the database.

| Variable | Requirement | Purpose |
| --- | --- | --- |
| `DW_AUTH_TOKEN` | Required secret | Shared bearer token with access to all API roles. |
| `DB_CONNECTION` | Set by template | `pgsql` selects PostgreSQL. |
| `DB_URL` | Bound by provider | PostgreSQL connection URL. For a new install, use an empty database and grant the Server user permission to create tables in `public`. |
| `DB_SSLMODE` | Set by template | `require` enforces TLS for database connections. |
| `DW_BIND_ADDRESS` | Image default | `0.0.0.0:8080`. On Render the template also sets the platform's `PORT` to `8080`. |
| `DW_WORKER_TOKEN`, `DW_OPERATOR_TOKEN`, `DW_ADMIN_TOKEN` | Optional secrets | Role-scoped bearer tokens. Use the worker token in SDK workers when configured. |

Keep namespace external payload storage disabled on these templates. They use
ephemeral container filesystems. On a Docker host, mount `/app/database` for
[SQLite](server-reference.md#official-image--sqlite) and `/app/storage`
if you enable [native local external payload storage](contracts/external-payload-storage.md#native-local-storage-policy-changes).
For a single-host MySQL deployment, use the [published Compose stack](server-reference.md#official-image--compose).

Before upgrading, check the [release notes](https://github.com/durable-workflow/server/releases)
and back up PostgreSQL. Run `docker buildx imagetools inspect durableworkflow/server:<release-tag>`
and compare its top-level `Digest` to the `FROM` digest in `Dockerfile.deploy`
at the revision you want to deploy.

- **Render** has a [Deploy a specific commit](https://render.com/docs/deploys#deploying-a-specific-commit)
  action under **Manual Deploy**. Select the verified commit there.
- **DigitalOcean** pulls the latest revision of the connected branch when you
  choose [Actions → Deploy](https://docs.digitalocean.com/products/app-platform/how-to/manage-deployments/#view-your-apps-deployments-using-the-control-panel).
  Check that branch’s current revision before deploying.

To control when the pin changes, fork the repository, change the repository
URL in your provider manifest to your fork, and deploy from that fork.
