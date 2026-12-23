# Database

The Server keeps everything in one database: SQLite, PostgreSQL, MySQL or MariaDB.

## Upgrade the schema

The Server creates its tables in an empty database, but it never changes an
existing schema by itself. If a new release needs a newer schema, it stops at the
start with `native_schema_upgrade_required`. The release notes say when that's the
case. Patch releases never change the schema.

[Upgrading the Server](upgrading.md) has the steps, the backups and the way back.

### What `schema-upgrade` does

The table `dw_server_schema` holds the version of the schema, its engine and its
checksum, and `_sqlx_migrations` one SQLx migration. 3.76.0 has version 34 on
every database. It upgrades the schema of 3.59.0 to 3.75.1 (version 33 on MySQL,
32 on MariaDB, 31 on PostgreSQL, 29 on SQLite) in one step and refuses everything
else before its first change. It recognizes the earlier schema by its marker, its
checksum and a comparison of every table.

The files are in `migrations/<database>/`:

- `schema.sql` creates the complete schema on an empty database;
- `0034_from_3.59.sql` (SQLite and PostgreSQL) changes the schema of 3.59.0. The
  step on MySQL and MariaDB is in `mysql.rs`;
- on MySQL and MariaDB, a catalog of the earlier schema, for the check before
  the step.

A test per database compares the result of the step with `schema.sql`, and
`scripts/ci/schema_upgrade.py` upgrades databases that released images made,
with open runs in them.

SQLite and PostgreSQL upgrade in one transaction. MySQL and MariaDB commit each
change of a table at once, so the engine in `dw_server_schema` is
`rust-upgrading` during the step. Every version refuses such a database with
`native_schema_upgrade_incomplete`, and `schema-upgrade` goes on from any point.

The step puts every open run into `dw_run_summary_outbox`. The maintenance loop
of the first Server that starts writes a summary for each, 16 runs per
transaction.

## Triggers on MySQL and MariaDB

3.76.0 and later have no triggers. For 3.75.1 and older, see
[their documentation](https://github.com/durable-workflow/server/blob/3.75.1/docs/native-crate.md#child-summary-checkpoints-on-mysql-and-mariadb).

## Prepared statements

On MySQL and PostgreSQL, each Server holds 4 connections and keeps up to 200
prepared statements on each. `DW_NATIVE_DB_STATEMENT_CACHE_CAPACITY` changes the
number, from `0` to `4095`. The Server uses about 160 different statements in
normal work, so a much smaller number makes it slower.

MySQL allows 16,382 prepared statements for all clients together
(`max_prepared_stmt_count`) and refuses more with error 1461. With the defaults
that's enough for 20 Servers on one database. For more, raise that limit or lower
the number per connection. `SHOW GLOBAL STATUS LIKE 'Prepared_stmt_count'` shows
the current use.

## Cleaning up after polls

Finished polls leave small rows behind. Every second the Server deletes up to 256
of them. `DW_NATIVE_POLL_SWEEP_INTERVAL_MS` (default `1000`) and
`DW_NATIVE_POLL_SWEEP_BATCH_SIZE` (default `256`) change that. An expired row is
ignored even before it is deleted.
