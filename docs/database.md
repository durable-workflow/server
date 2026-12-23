# Database

The Server keeps everything in one database: SQLite, PostgreSQL, MySQL or MariaDB.

## Upgrade the schema

The Server creates its tables when it first starts on a database, and upgrades those of an
earlier release when it starts. The release notes say when a release changes the
schema. Patch releases never do.

[Upgrading the Server](upgrading.md) has the steps, the backups and the way back.

### What an upgrade does

The table `dw_server_schema` holds the version of the schema, its engine and its
checksum, and `_sqlx_migrations` one SQLx migration. 3.77.0 has version 35 on
every database. It upgrades the schema of 3.76.0 (version 34) in one step and
refuses everything else. It recognizes the earlier schema by its marker and its
checksum, and on MySQL and MariaDB also by a comparison of every table.

The files are in `migrations/<database>/`:

- `schema.sql` creates the complete schema on an empty database;
- `0035_from_3.76.sql` (SQLite and PostgreSQL) changes the schema of 3.76.0. The
  step on MySQL and MariaDB is in `mysql.rs`, and the indexes that it drops are in
  `mysql/0035_superfluous_indexes.txt`.

A test per database compares the result of the step with `schema.sql`, and
`scripts/ci/schema_upgrade.py` starts the Server on a database of the previous
release with open runs in it.

SQLite and PostgreSQL upgrade in one transaction. MySQL and MariaDB commit each
change of a table at once, so the engine in `dw_server_schema` is
`rust-upgrading` during the step. Every version refuses such a database with
`native_schema_upgrade_incomplete`, except the new one, which goes on from any
point when it starts.

## What you may add

At every start, the Server checks that its own tables, columns, constraints and
indexes are there and unchanged. It ignores everything else: extensions such as
`pg_stat_statements`, your own tables, views, functions and triggers, other
schemas, and additional indexes on the Server's tables. An additional column or
constraint in one of the Server's tables is refused, because it can make every
write fail.

If something of the Server is missing or changed, it doesn't start, and the log
names it. PostgreSQL uses the schema `public`.

## Triggers on MySQL and MariaDB

3.76.0 and later create no triggers. For 3.75.1 and older, see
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
