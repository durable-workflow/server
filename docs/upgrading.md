# Upgrading the Server

Most releases need only a new image. A release that changes the tables says so
in its notes. Its Server then doesn't start on the old tables. It says
`native_schema_upgrade_required`, changes nothing, and waits for the command
`schema-upgrade`.

## Which steps you need

| Your database comes from | Steps |
| --- | --- |
| 3.76.0 or later | A new image, and `schema-upgrade` if the release notes ask for it |
| 3.59.0 to 3.75.1 | [One upgrade](#upgrade-the-database) |
| 3.0.0 to 3.58.x | [Two upgrades](#from-358-or-older): first with 3.75.1, then with the new version |
| the PHP Server (2.x) | [Two steps](#from-the-php-server): the takeover with 3.75.1, then the upgrade with the new version |

If you skip a step, the new version refuses the database without changing it,
and its message names the next command.

## Upgrade the database

1. Stop every Server on the database. Workers can stay connected: they wait
   and try again.
2. [Make a backup](#backups). It is the only way back.
3. Run `schema-upgrade` once with the **new** image and the Server's own `DB_*`
   settings.
4. Start the new version.

With the published Compose file:

```bash
docker compose -f docker-compose.published.yml stop server
# Make the backup here. Then set DW_SERVER_IMAGE to the new version, or
# download its Compose file.
docker compose -f docker-compose.published.yml pull server
docker compose -f docker-compose.published.yml run --rm --no-deps server schema-upgrade
docker compose -f docker-compose.published.yml up -d --wait
```

With plain Docker, here for PostgreSQL:

```bash
docker run --rm --network "$NETWORK" -e DB_CONNECTION=pgsql -e DB_HOST \
  -e DB_DATABASE -e DB_USERNAME -e DB_PASSWORD durableworkflow/server:3.76.0 schema-upgrade
```

The command prints one JSON line. `"status":"upgraded"` means that it's done,
`"status":"current"` that there was nothing to do. On Kubernetes, the Helm chart
runs the command for you: see
[Native schema upgrades](../k8s/helm/durable-workflow/README.md#native-schema-upgrades).

### MySQL: use the administrator once

Up to 3.75.1, the Server kept triggers, a view and a function in a MySQL or
MariaDB database. 3.76.0 removes them. MySQL lets an ordinary user remove only
the ones it created itself. In the published Compose file, `root` created them,
so run the upgrade to 3.76.0 as `root`:

```bash
read -rs DB_PASSWORD; export DB_PASSWORD   # type the password of root, DB_ROOT_PASSWORD in the Compose file
docker compose -f docker-compose.published.yml run --rm --no-deps \
  -e DB_USERNAME=root -e DB_PASSWORD server schema-upgrade
unset DB_PASSWORD
```

If the user lacks a right, the command changes nothing and says
`native_schema_upgrade_rights_required`. The Server itself needs only the
ordinary user, before and after the upgrade.

### If the upgrade is interrupted

- **SQLite and PostgreSQL** upgrade in one transaction. After an interruption
  the database is as it was before.
- **MySQL and MariaDB** keep each change of a table at once. After an
  interruption every version of the Server refuses the database with
  `native_schema_upgrade_incomplete`.

In both cases, keep every Server stopped and run `schema-upgrade` again. It goes
on where it stopped.

### After the upgrade

The first Server that starts writes a new summary for every open run, a few at a
time, while it already serves. With many thousands of open runs that takes some
minutes. Until then, the lists in Waterline and `dw` can show an older state of
some open runs. The runs themselves aren't affected.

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
2. Run `schema-upgrade` with the image `durableworkflow/server:3.75.1`.
3. Run `schema-upgrade` with the new version.
4. Start the new version.

```bash
for version in 3.75.1 3.76.0; do
  docker run --rm --network "$NETWORK" -e DB_CONNECTION=pgsql -e DB_HOST \
    -e DB_DATABASE -e DB_USERNAME -e DB_PASSWORD "durableworkflow/server:$version" schema-upgrade || break
done
```

You don't have to start 3.75.1 in between, and one backup before the first step
is enough. On MySQL with binary logging, 3.75.1 can print a warning about
triggers that it may not create. That's fine here.

## From the PHP Server

The PHP Server (2.x) is retired. 3.75.1 is the last version that takes its
database over, with every open run:

1. Follow the
   [guide for the PHP Server](https://github.com/durable-workflow/server/blob/3.75.1/docs/rust-server-upgrade-takeover.md)
   up to and including `upgrade-takeover`, with the image
   `durableworkflow/server:3.75.1` for each of its commands.
2. Don't start 3.75.1. Run `schema-upgrade` with the new version, as
   [above](#upgrade-the-database), and start the new version.

The new version refuses the database of a PHP Server with
`database_of_php_server`. What the Server does differently from the PHP Server
is listed in the same guide, under
[Behavior that differs from PHP 2.x](https://github.com/durable-workflow/server/blob/3.75.1/docs/rust-server-upgrade-takeover.md#behavior-that-differs-from-php-2x).

## Refusals

| Reason | What to do |
| --- | --- |
| `native_schema_upgrade_required` | [Upgrade the database](#upgrade-the-database) |
| `native_schema_too_old` | [Upgrade with 3.75.1 first](#from-358-or-older) |
| `database_of_php_server` | [Take the database over with 3.75.1 first](#from-the-php-server) |
| `native_schema_upgrade_incomplete` | Run `schema-upgrade` again |
| `native_schema_upgrade_rights_required` | Run `schema-upgrade` as the [administrator of the database](#mysql-use-the-administrator-once) |
| `native_initialization_busy` | Another Server creates or upgrades the tables. Wait until it has finished |
| `native_schema_newer_than_binary` | A newer version upgraded the database. Start that version, or [go back](#going-back) |
| `native_schema_catalog_mismatch`, `native_migration_history_mismatch` | Somebody changed the tables, or a backup was restored in part. Restore a complete backup |
| `native_schema_not_initialized` | The database is empty. Check `DB_DATABASE`, or start the Server to create the tables |
