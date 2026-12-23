# Upgrading the Server

Start the new image on the same database. If a release changes the tables, the
Server upgrades them when it starts, and its notes say so. Running workflows go
on.

| Your database comes from | Steps |
| --- | --- |
| 3.59.0 or later | [Start the new version](#upgrade-the-database) |
| 3.0.0 to 3.58.x | [One step with 3.75.1 first](#from-358-or-older) |
| the PHP Server (2.x) | [The takeover with 3.75.1 first](#from-the-php-server) |

The Server refuses a database that is too old without changing it, and its
message names the next command.

## Upgrade the database

1. If the release changes the tables, stop every Server on the database and
   [make a backup](#backups). It is the only way back. Workers can stay
   connected: they wait and try again.
2. Start the new version.

With the published Compose file:

```bash
docker compose -f docker-compose.published.yml stop server
# Make the backup here. Then set DW_SERVER_IMAGE to the new version, or
# download its Compose file.
docker compose -f docker-compose.published.yml pull server
docker compose -f docker-compose.published.yml up -d --wait
```

After an upgrade the log of the Server says:

```text
This version has upgraded the database. Older versions can't use it any more.
```

If several Servers start at once, one upgrades the database and the others wait.
SQLite and PostgreSQL upgrade in one transaction, so an interrupted upgrade
leaves the database as it was. On MySQL and MariaDB, start the new version again:
it goes on where it stopped.

The command `schema-upgrade` of the image does the same without starting a
Server. The Helm chart runs it before it starts the new pods: see
[Native schema upgrades](../k8s/helm/durable-workflow/README.md#native-schema-upgrades).

On MySQL, the log can also hold a line like this one:

```text
This user may not remove the view and the function dw_child_summary_catalog. The Server doesn't use them, and they can stay. …
```

The upgrade is complete all the same. The line appears if the Server once ran
as an administrator of the database, for example `root`, and now has an
ordinary user.

## Backups

Make the backup while every Server is stopped. If a namespace stores
[external payloads](contracts/external-payload-storage.md) in files, copy that
directory as well.

**SQLite.** Copy the database file, and the files beside it whose names end in
`-wal` and `-shm`, if there are any:

```bash
docker run --rm -v <database-volume>:/from:ro -v "$PWD":/to --user 0 \
  --entrypoint sh durableworkflow/server:3.75.1 -c 'cp /from/database.sqlite* /to/'
```

**MySQL:**

```bash
docker compose -f docker-compose.published.yml exec -T mysql \
  sh -c 'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysqldump -uroot --single-transaction --quick --hex-blob --no-tablespaces --routines --set-gtid-purged=OFF "$MYSQL_DATABASE"' \
  > durable-workflow.sql
tail -n 1 durable-workflow.sql   # must read: -- Dump completed on ...
```

**MariaDB:**

```bash
mariadb-dump --single-transaction --quick --hex-blob --no-tablespaces --routines \
  -h "$DB_HOST" -u root -p "$DB_DATABASE" > durable-workflow.sql
tail -n 1 durable-workflow.sql   # must read: -- Dump completed on ...
```

**PostgreSQL:**

```bash
pg_dump -Fc -h "$DB_HOST" -U "$DB_USERNAME" "$DB_DATABASE" > durable-workflow.dump
```

## Going back

There is no downgrade. The earlier version refuses an upgraded database with
`native_schema_newer_than_binary` and doesn't change it. To go back, restore the
backup into an **empty** database and start the earlier version on that one.
What happened after the backup is lost.

```bash
mysql --binary-mode -h "$DB_HOST" -u root -p "$NEW_DATABASE" < durable-workflow.sql   # MySQL; MariaDB: mariadb
pg_restore --no-owner --exit-on-error -h "$DB_HOST" -U "$DB_USERNAME" -d "$NEW_DATABASE" durable-workflow.dump
```

The command `schema-check` of the image that you will start checks a restored
database without changing it. See
[Back up and restore a self-hosted Server](self-hosted-backup-and-restore.md).

## From 3.58 or older

Newer versions know only the tables of 3.59.0 and later. They refuse an older
database with `native_schema_too_old`. 3.75.1 knows every version since 3.0.0, so
it does the first half:

1. Stop every Server and make a backup.
2. Run `schema-upgrade` with the image `durableworkflow/server:3.75.1`:

   ```bash
   docker run --rm --network "$NETWORK" -e DB_CONNECTION=pgsql -e DB_HOST \
     -e DB_DATABASE -e DB_USERNAME -e DB_PASSWORD durableworkflow/server:3.75.1 schema-upgrade
   ```

3. Start the new version.

On MySQL with binary logging, 3.75.1 can print a warning about triggers that it
may not create. That's fine here.

## From the PHP Server

The PHP Server (2.x) is retired. 3.75.1 is the last version that takes its
database over, with every open run:

1. Follow the
   [guide for the PHP Server](https://github.com/durable-workflow/server/blob/3.75.1/docs/rust-server-upgrade-takeover.md)
   up to and including `upgrade-takeover`, with the image
   `durableworkflow/server:3.75.1` for each of its commands.
2. Don't start 3.75.1. Start the new version.

The new version refuses the database of a PHP Server with
`database_of_php_server`. What the Server does differently from the PHP Server
is listed in the same guide, under
[Behavior that differs from PHP 2.x](https://github.com/durable-workflow/server/blob/3.75.1/docs/rust-server-upgrade-takeover.md#behavior-that-differs-from-php-2x).

## Refusals

| Reason | What to do |
| --- | --- |
| `native_schema_upgrade_required` | Only the commands `schema-check` and `backup-hold` say so. Start the Server once |
| `native_schema_too_old` | [Upgrade with 3.75.1 first](#from-358-or-older) |
| `database_of_php_server` | [Take the database over with 3.75.1 first](#from-the-php-server) |
| `native_schema_upgrade_incomplete` | Start the new version again. It goes on where it stopped |
| `native_schema_upgrade_rights_required` | Give the database user the rights `TRIGGER` and `DROP` on the database, and start again |
| `native_initialization_busy` | Another Server creates or upgrades the tables. Wait until it has finished |
| `native_schema_newer_than_binary` | A newer version upgraded the database. Start that version, or [go back](#going-back) |
| `native_schema_catalog_mismatch`, `native_migration_history_mismatch` | Somebody changed the tables, or a backup was restored in part. Restore a complete backup |
| `native_schema_not_initialized` | The database is empty. Check `DB_CONNECTION` and `DB_DATABASE`, or start the Server to create the tables |
