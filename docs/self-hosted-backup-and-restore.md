# Back up and restore a self-hosted Server

This procedure applies to the published Compose stack,
`docker-compose.published.yml`: the native Server with MySQL and its local
external-payload volume (`server_storage`), or a shared S3-compatible
external-payload store. To keep one run's history and its external payload
bytes beyond retention, use a [self-contained verified history
archive](history-archives.md) instead of a database recovery point.

A backup is a recovery point, not a live migration. It holds what was
committed before the Server stopped. For a planned move, keep the source
fenced after the backup and move traffic only to the restored replacement.

Keep the exact Server image digest, Compose file, environment and
`DW_SERVER_KEY` (if you set one) with the backup. Protect that bundle as a
secret. The external-payload volume or bucket, with every namespace prefix the
database refers to, is part of the same recovery point. A MySQL dump alone is
incomplete when any namespace stores external payloads.

## Take a recovery point

Native's logical-backup procedure dumps a stopped database
([Native MySQL logical backups](native-crate.md#native-mysql-logical-backups)).
No Server process runs while you copy, so nothing reclaims external payload
objects between the dump and the object copy.

1. Create a protected backup directory. Record the Server image digest, Compose
   file, environment, external-payload store and namespace prefixes. Copy the
   environment only into an encrypted or otherwise access-controlled location.

   ```bash
   umask 077
   BACKUP_DIR="backup-$(date -u +%Y%m%dT%H%M%SZ)"
   mkdir "$BACKUP_DIR"
   ```

2. Drain or stop your SDK workers, then stop the Server. MySQL keeps running.

   ```bash
   docker compose --env-file durable-workflow.prod.env \
     -f docker-compose.published.yml stop server
   ```

3. Dump the database, including stored routines. `--routines` carries the
   checkpoint catalog function; without it a restore stops at the
   `dw_child_summary_catalog` view.

   ```bash
   docker compose --env-file durable-workflow.prod.env \
     -f docker-compose.published.yml exec -T mysql \
     sh -c 'MYSQL_PWD="$MYSQL_PASSWORD" mysqldump -u"$MYSQL_USER" --single-transaction --quick --hex-blob --no-tablespaces --routines --set-gtid-purged=OFF "$MYSQL_DATABASE"' \
     > "$BACKUP_DIR/database.sql" 2> "$BACKUP_DIR/database.stderr"
   ```

   Check the command status, a nonempty SQL file, its completion footer and
   *all* stderr: exit status and footer alone are insufficient. Record a
   SHA-256 digest of the accepted SQL file.

4. Copy the external payloads. For the local store, archive the
   `server_storage` volume. For an S3-compatible store, use the provider's
   object-copy tooling for every key under every configured namespace prefix.
   Save each key, byte count and SHA-256 of the copied body in a manifest and
   verify each saved body. Do not use an S3 ETag as a general SHA-256
   substitute.

5. Start the Server again and confirm `/api/ready`.

   ```bash
   docker compose --env-file durable-workflow.prod.env \
     -f docker-compose.published.yml up -d --wait
   ```

Keep the SQL, object bodies and manifest, image digest and protected
environment together. Test each recovery point by restoring it into an
isolated stack.

An online database snapshot taken while the Server runs is not a qualified
native recovery point. If you copy S3 objects while a Server runs, hold payload
reclamation for the copy with the admin
[backup hold endpoints](contracts/external-payload-storage.md#coordinating-online-backups)
and release the hold afterwards.

## Restore into an isolated replacement

1. Prepare a **fresh** MySQL volume and a separate external-payload volume,
   bucket or prefix. Keep customer traffic and SDK workers away. Reuse the
   backed-up Server image digest, `DW_SERVER_KEY` and authentication settings.
   Do not point an active source and a replacement at the same mutable object
   prefix.
2. Start only MySQL in the replacement Compose project. Import the accepted
   SQL file into the empty database with `--binary-mode`. Review import stderr.

   ```bash
   docker compose --env-file restored.env \
     -f docker-compose.published.yml up -d --wait mysql
   docker compose --env-file restored.env \
     -f docker-compose.published.yml exec -T mysql \
     sh -c 'MYSQL_PWD="$MYSQL_PASSWORD" mysql --binary-mode -u"$MYSQL_USER" "$MYSQL_DATABASE"' \
     < "$BACKUP_DIR/database.sql"
   ```

   Import as the application account, as above, or as an account that may keep
   the dump's definers. The checkpoint triggers, function and view must be
   defined by the account the Server connects as.

3. Restore the external payloads to the replacement store. Read each target
   body back and compare its length and SHA-256 to the manifest **before**
   starting the Server. A successful upload response alone is insufficient.
4. Check the restored schema with the image you will start. `schema-check` is
   read-only; it verifies the catalog, triggers, function, view and definers.
   If the recovery point carries a backup hold, release it by its recorded
   owner before any Server starts (`backup-hold inspect` reads it without
   changing anything).

   ```bash
   docker compose --env-file restored.env \
     -f docker-compose.published.yml run --rm --no-deps server schema-check
   docker compose --env-file restored.env \
     -f docker-compose.published.yml run --rm --no-deps server backup-hold inspect
   ```

5. Start the stack. Verify `/api/ready` and an authorized and an unauthorized
   request.

   ```bash
   docker compose --env-file restored.env \
     -f docker-compose.published.yml up -d --wait
   ```

6. Compare acknowledged workflow IDs, run IDs, histories and payload bytes to
   the source inventory. Register workers on the expected queues and verify
   pending workflow and activity tasks, due timers, outputs and completion
   counts before moving traffic. Keep the former stack fenced once the
   replacement serves writes. An activity that was leased at the recovery
   point returns to `ready` after its lease expires, and a new worker
   completes it once.

PostgreSQL deployments follow the same order with `pg_dump` and `pg_restore`
(or `psql`) into an empty database, then `schema-check`.

To move a PHP 2.x Server database onto native, use the
[Native takeover runbook](rust-server-upgrade-takeover.md); a PHP backup is
restored and taken over there, not started by the native image directly.
