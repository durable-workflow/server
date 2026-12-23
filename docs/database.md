# Database

The Server keeps everything in one database: SQLite, PostgreSQL, MySQL or MariaDB.

## Upgrade the schema

The Server creates its tables in an empty database, but it never changes an
existing schema by itself. If a new release needs a newer schema, it stops at the
start with `native_schema_upgrade_required`. The release notes say when that's the
case. Patch releases never change the schema.

1. Stop every Server that uses the database.
2. [Back up the database](self-hosted-backup-and-restore.md). There is no way back
   except this backup.
3. Run `schema-upgrade` once with the new image and the same `DB_*` settings:

   ```sh
   docker run --rm -e DB_CONNECTION=pgsql -e DB_HOST \
     -e DB_DATABASE -e DB_USERNAME -e DB_PASSWORD "$IMAGE" schema-upgrade
   ```

4. Start the new Servers.

Running it on a current database changes nothing and prints `"status":"current"`.
The command recognizes each earlier schema exactly and refuses anything else
before it changes a table.

If it's interrupted, run it again. SQLite and PostgreSQL upgrade in one
transaction. MySQL and MariaDB can't, so the database is marked first, and every
Server refuses it with `native_schema_upgrade_incomplete` until the upgrade has
finished.

A Server that is older than its database refuses to start with
`native_schema_newer_than_binary`.

Some upgrades rewrite a large table and take time in proportion to its size:
`workflow_runs` when upgrading past schema 29 (MySQL) or 28 (MariaDB), and on
MySQL every table with JSON columns when upgrading past schema 12. A million
history rows took about two minutes on a small MySQL server.

## Triggers on MySQL and MariaDB

A few triggers tell the Server when it has to count the children of a large
parallel group again. MySQL refuses to create triggers if binary logging is on,
`log_bin_trust_function_creators` is off and the account isn't an administrator.
That is what a plain MySQL 8 does.

The Server works without them. Results are the same, but each child that finishes
in a large group takes longer. The log names the missing setting or right, and
every start tries again to add the triggers.

To add them, choose one:

- Set `log_bin_trust_function_creators=1` on the database server and restart the
  Server.
- Let an administrator do it. Run the `schema-checkpoint-ddl` command with the
  Server's `DB_*` settings. It prints SQL that names the Server's account as the
  definer. The administrator runs that SQL, and you restart the Servers. The
  published Compose file does this by itself.

The account needs the `TRIGGER` right to see the triggers. You can add or remove
them at any time. Releases before 3.75.1 refuse a database without them with
`native_schema_catalog_mismatch`.

An upgrade can stop with `native_child_checkpoint_trigger_privilege_required` if
an administrator installed the stored function. Keep the Servers stopped, let the
administrator run the output of `schema-checkpoint-ddl`, and run `schema-upgrade`
again.

## Back up MySQL with mysqldump

Stop every Server, and include stored routines:

```sh
mysqldump --single-transaction --quick --hex-blob --no-tablespaces --routines \
  --set-gtid-purged=OFF "$DB_DATABASE" > server-backup.sql
```

Without `--routines`, a restore stops with `ERROR 1305` at the view
`dw_child_summary_catalog`.

Restore into an empty database with `mysql --binary-mode`, as the Server's own
account or one that may keep the definers of the dump. Then run `schema-check`
with the image you're going to start.

Databases created by 3.22.0 to 3.35.0 can have triggers whose dump doesn't
restore: `ERROR 1064` near `*/`. From 3.35.1 the log says
`native_checkpoint_triggers_need_repair` for them, and `schema-upgrade` repairs
them while every Server is stopped. For a dump from before the repair, see the
[notes of 3.35.1](releases/3.35.1.md#restore-a-backup-taken-before-3351).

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
