# SQLx PostgreSQL driver patch

This directory contains the official `sqlx-postgres` 0.9.0 crate with one
backported driver correction, one native tagging patch, two reply bounds and a
row copy with one value replaced. Its published
archive has SHA-256
`87a2bdd6e83f6b3ea525ca9fee568030508b58355a43d0b2c1674d5f79dcd65e` (the
`Cargo.lock` checksum it replaces) and VCS commit
`003b698e99e024f3621b8043a2426fde5b741171`.

## A transaction cancelled during BEGIN is rolled back

`PgTransactionManager::begin` raised `transaction_depth` only after the
`BEGIN` round trip. `start_rollback`, which both its own guard and
`Transaction`'s drop call, does nothing while the depth is zero. A future
dropped during that round trip therefore left the server inside a transaction
with no `ROLLBACK` queued, and the pool handed the connection to the next
borrower, whose statements ran inside it.

Native hit this in the shared fixtures (Server #673's run 40195442238,
`postgres-storage (existing-php-matrix, sdk-directions)`). A request dropped
mid-`BEGIN` left a pooled connection in a transaction. The scheduler's pooled
timer probe then ran inside it, and native's read snapshot
(`BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY`) failed with 25001 ("SET
TRANSACTION ISOLATION LEVEL must be called before any query"), aborting the
transaction. Every later statement on that connection failed with 25P02, so
the node reported its storage unavailable for the rest of the run.

`src/transaction.rs` takes upstream's fix unchanged: commit
[`f1e94ec34dd5`](https://github.com/launchbadge/sqlx/commit/f1e94ec34dd5)
("fix(postgres): roll back a transaction cancelled during BEGIN", launchbadge/sqlx
#4394, merged 2026-09-09, not yet in a release). The depth is claimed before
the round trip and unwound if the `BEGIN` did not take, so a cancelled or
failed `BEGIN` queues a `ROLLBACK`. All other upstream source is retained,
apart from the tagging patch below.

`qualification_a_begin_cancelled_in_flight_leaves_no_transaction_behind` in
`rust/src/runtime/postgres.rs` cancels a pooled `BEGIN` while its round trip
is held open, then checks that the backend is `idle`, and that the
scheduler's order on that same connection succeeds: a pooled probe, native's
read snapshot `BEGIN`, then a pooled statement. It fails with the published
driver and passes with this correction.

## Protocol failures during connection setup are tagged

`ConnectOptions::connect` (`src/options/connect.rs`) prefixes a
`sqlx::Error::Protocol` raised while the connection is being set up with
`CONNECTION_SETUP_PROTOCOL_PREFIX` (`"connection setup: "`, exported from
`src/lib.rs`). Every pool connection and every direct `connect_with` goes
through this one entry point. Other error variants, and protocol failures
on an established connection, are unchanged.

Upstream raises the same `Protocol` variant whether a proxy or a starting
server answers the handshake with bytes the driver cannot parse, or whether a
query hits a client-side encoding limit. The first is a passing backend
condition during a failover; the second is a request fault. Native Server's
shared transient check (`worker_incarnations::transient_reason`) reads the
prefix, so only setup-phase protocol failures become a retryable 503.

`worker_incarnations::a_garbled_{postgres,mysql}_handshake_is_transient`
connects to a local listener that answers the handshake with invalid bytes and
checks the tagged error and its classification.
`only_connection_setup_protocol_failures_are_transient` checks that the
exported prefix matches the server's and that untagged protocol failures stay
non-transient.

Remove this directory and its `[patch.crates-io]` entry only once a
published `sqlx-postgres` release contains the BEGIN fix and lets a caller
tell a protocol failure during connection setup from one on an established
connection. Otherwise `transient_reason` must get that distinction another
way first. The server keeps its own copy of the prefix, so a release build
would still compile without the tag, and garbled handshakes would silently
become non-retryable again; only the tests above would catch it.

## A reply after an unanswered ping is bounded

Native Server's pre-checkout ping waits at most one second for the database
and then hands the connection out (Server #1355). The driver already tracks
the unanswered `Sync` as a pending `ReadyForQuery`, which the next command
drains first. `PgConnection::bound_unanswered_replies`
(`src/connection/mod.rs`) sets a deadline on the stream while one is pending
(`reply_deadline` in `src/connection/stream.rs`). Each message read races it,
the first message that arrives clears it, and a read that runs past it fails
with an I/O `TimedOut` error, and so does every later read, so the
connection is discarded when it returns to the pool even if the replies turn
up. The read itself
stays cancel-safe: a timed-out read consumes nothing. Native Server sets 45
seconds; reads on any other connection are unchanged.

`runtime::postgres::tests::qualification_a_connection_whose_ping_went_unanswered_fails_within_its_reply_bound`
holds every reply after the ping and requires the statement to fail within
the bound and the connection to be replaced. Remove this change only when a
reviewed published driver lets a caller bound the wait for a reply, or when
the server no longer hands out a connection whose ping went unanswered.

## Every read can be bounded

Native Server bounds every reply on its runtime pool connections, not only
the first reply after an unanswered ping (Server #1368). A peer that went
silent without a reset would otherwise hold a statement in flight, or the
pool's release ping, until the operating system gave up on it.

`PgConnection::set_reply_timeout` (`src/connection/mod.rs`) sets
`reply_timeout` on the stream (`src/connection/stream.rs`). While it is set,
each message read must complete within it; the unanswered-ping
`reply_deadline` still applies, and the earlier of the two wins. A read that
runs past either sets `reply_failed`, and every later read fails at once with
the same I/O `TimedOut` error, so the pool discards the connection. The read
stays cancel-safe. With neither set, reads are unchanged. Native Server sets
45 seconds for statements, which `statement_timeout` (30 s) ends sooner on a
healthy server, and 5 seconds for the release ping. Socket flushes
(`PgStream::flush`, used by `send` and every executor/connection flush) share
the same bound (`reply_deadline` / `reply_timeout`) so a large write to a peer
that stopped reading also times out, sets `reply_failed`, and causes the pool
to discard the connection (Server #1385).

`runtime::postgres::tests::qualification_a_statement_in_flight_on_a_silent_peer_fails_within_its_reply_bound`,
`qualification_a_release_on_a_silent_peer_ends_within_its_reply_bound`, and
`qualification_a_large_write_to_a_non_reading_peer_fails_within_its_bound`
hold every reply and require the statement, and the return to the pool, to
end within a shortened bound and the connection to be replaced. Remove this
change only when a reviewed published driver lets a caller bound each read,
or when the server bounds silent peers another way.

## A row can be copied with one value replaced

Native Server's per-transaction run snapshot keeps a run row it read and
serves it again inside the same transaction (Server #1683). Three writes the
transaction makes to that row are fully determined by the values they store:
the history counter, `status='waiting'` and the sticky owner and expiry.
Without a way to apply them to the cached row, every later read of the run
in that transaction went back to the server.

`PgRow::with_value` (`src/row.rs`, exported with `PgRowValue` from
`src/lib.rs`) returns a copy of a binary-format row, as prepared statements
return, with one column's value replaced. The value is encoded as the server
encodes that column type in a binary data row: a big-endian `int2`, `int4`
or `int8`, range-checked; `text`, `varchar` or `name` bytes; or a
`timestamp`/`timestamptz` as microseconds since 2000-01-01. NULL clears the
value. The copy appends the new bytes to a copy of the row's storage and
keeps the statement metadata. A text-format row, an unknown column, or a
value the column type cannot hold is an error, and the original row is
unchanged. Nothing else in the driver calls it.

The run snapshot's debug check reads the row again after every patched hit
and compares each decoded column with the copy.
`runtime::postgres::tests::qualification_continuation_v2_transition_state`
and `qualification_v2_step_statements` patch the counter, status and sticky
columns and require the copy to decode as the server's own row. Remove this
change only when a reviewed published driver offers an equivalent, or when
the server no longer patches cached rows.
