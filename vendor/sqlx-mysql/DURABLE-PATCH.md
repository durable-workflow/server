# SQLx MySQL driver patches

This directory contains the official `sqlx-mysql` 0.9.0 crate with eight scoped
patches. Its published archive has
SHA-256
`90b8020fe17c5f2c245bfa2505d7ef59c5604839527c740266ad2214acebea27` and VCS
commit `003b698e99e024f3621b8043a2426fde5b741171`.

`MySqlConnection::close_hard` drops the owned connection instead of awaiting
TLS shutdown. SQLx defines this operation as immediate closure without graceful
shutdown. Awaiting shutdown can retain a pool slot after a cancelled operation
and a timed-out reset when the peer's TLS reply is unavailable. Graceful close,
Rustls and certificate/hostname validation are unchanged.

The real regression in `rust/src/runtime/mysql_pool_tests.rs` preserves its
five-second reset and seven-second disposal budgets. It verifies fresh reads
after a cancelled BEGIN, a committed row after a lost COMMIT reply, disposal of
a stalled connection, replacement identity and preserved committed data.
The original and flush-before-gate TLS controls fail with the published driver;
both pass with this correction. Qualification and original evidence are in
[Server #429](https://github.com/durable-workflow/server/pull/429#issuecomment-6135933370).

## Statement closes leave with the next command

`COM_STMT_CLOSE` has no server reply. The published driver flushes it on its
own write: when its statement cache evicts a statement, and right after
executing a statement it does not cache. The next command is then a second
small write while the close is still unacknowledged, so Nagle's algorithm
holds it until the server's delayed acknowledgement, about 40 ms. SQLx does not
set `TCP_NODELAY`; PHP's mysqlnd and libmysqlclient do.

Inside the native transition lock, a transaction issues 30 to 48 statements,
so these stalls added up to holds of 0.3 to 1 s under load. A due timer
waiting behind them fired more than the 1 s maximum late (Server #714).

`MySqlStream::queue_packet` now buffers each close with the reset sequence
number that `send_packet` would use. On the path before the next command
(`wait_until_ready`), a buffer that holds only such closes is not flushed, so
they leave in the same write as that command. The server receives the same
packets in the same order. A connection dropped before its next command leaves
the close unsent; the server releases that connection's prepared statements
when it closes.

The public lifecycle is unchanged. `Connection::flush` sends every buffered
byte, queued closes included, and leaves `should_flush` false.
`clear_cached_statements` sends its closes before it returns. Neither needs a
later command.

Three tests in `rust/src/runtime/mysql_pool_tests.rs` record the TCP read
chunks a proxy receives from the client:
- `qualification_statement_close_leaves_with_the_next_command` fails with the
  published driver, where each close arrives as a chunk of its own, and passes
  with this correction;
- `qualification_explicit_flush_sends_queued_statement_closes` and
  `qualification_clearing_the_statement_cache_closes_them_now` prove the two
  lifecycle calls without a later command. Where the performance schema is on,
  the second also sees the server's statements for the connection drop from
  three to none.

All upstream source is retained. The source-code changes are in
`src/connection/mod.rs`, `src/connection/stream.rs`, `src/connection/tls.rs`,
`src/connection/establish.rs`, `src/connection/executor.rs`,
`src/options/connect.rs`, `src/row.rs` and `src/lib.rs`.
The packaged license-reference files are replaced with the full MIT and
Apache license texts from the same upstream commit. This file records the
patch; no upstream release is represented as containing it.

## A command in several segments goes out at once

A command with a large value leaves in several TCP segments. Nagle's algorithm
held the last one until the server's delayed acknowledgement, so each such
statement took about 40 ms. `MySqlConnection::establish` now opens the TCP
connection itself and sets `TCP_NODELAY` on it. This adds `tokio` with its
`net` feature to the crate's dependencies; SQLx's own `connect_tcp` offers no
way to set the option.

`qualification_a_large_value_is_written_at_once` fails with the published
driver and passes with this change.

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

## A returned session reports whether it is known to be idle

Native Server's pool `after_release` hook resets a returned session with
`ROLLBACK`, and the connection keeps its pool slot until the hook returns.
Resetting every return cost a round trip per checkout; during a database
stall those round trips kept slots busy for the whole stall (Server #1204).

The connection's server status now lives on `MySqlStream`
(`src/connection/stream.rs`; `src/connection/tls.rs` carries it through the
TLS upgrade, and `src/connection/establish.rs` no longer initialises a
separate field). Every reader of a status-bearing reply records it: the
final OK or EOF packet of a result in `src/connection/executor.rs`, the
terminal packets `wait_until_ready` drains for any caller, and the OK packet
of `ping` (`src/connection/mod.rs`). An error reply carries no status, so
`recv_packet` marks the status unknown until a later reply records one. A
`COM_STMT_PREPARE` is marked in flight from its send until its reply is
fully read (or its error reply arrives); its first packet would otherwise
parse as an OK packet with an arbitrary status. A parameter-count refusal
before an execute removes the result it registered for the command it
never sends, so a later drain does not wait for a reply that cannot come.

`MySqlConnection::read_pending_replies` reads the replies of commands
already sent, without sending anything: a result stream dropped after its
first row (`fetch_one`, `fetch_optional`) leaves the rest of its reply
unread although the server sent it with the row. It refuses a half-read
prepare, so the hook fails and SQLx discards the connection.
`MySqlConnection::is_idle_outside_transaction` is true only when no reply
is pending or unsent, no prepare is in flight, SQLx has no open
transaction, the status is known and that status has no transaction open.
The hook skips the reset only then; every other state is rolled back as
before.

The claim is limited to what the server reports: a session is reported idle
only when the last reply read was an OK or EOF packet whose status had no
transaction open and nothing has been sent since without its reply being
read. The reset only ever covered transactions: `ROLLBACK` releases neither
named locks nor table locks and does not restore session variables, so
skipping it changes nothing else. XA transactions are the one case where
the server status may not reflect what `ROLLBACK` would have acted on;
native Server never uses XA.

`runtime::mysql::pool_tests::qualification_pool_return_resets_only_sessions_not_known_idle`
counts the `ROLLBACK` commands a recording proxy receives: none after an
autocommit read or an acknowledged commit; one for a plain-SQL transaction,
which ends; a reset for a dropped SQLx transaction; and a reset after a
duplicate-key error under `autocommit=0`, whose InnoDB transaction ends.
`qualification_pool_return_discards_a_cancelled_statement_prepare` holds a
prepare reply, cancels the prepare and requires the session to be replaced.

Remove this override only when a reviewed published driver provides
equivalent hard-close behavior and statement-close batching (or
`TCP_NODELAY`), passes the same database and TLS qualification, and lets a
caller tell a protocol failure during connection setup from one on an
established connection. Otherwise `transient_reason` must get that
distinction another way first. The server keeps its own copy of the prefix,
so a release build would still compile without the tag, and garbled
handshakes would silently become non-retryable again; only the tests
above would catch it.

The session-state report has its own removal condition: remove it only when
a reviewed published driver lets a caller tell, with the same guarantees,
that a returned session is idle outside a transaction, or when the server's
pool-return hook resets every returned session again.

## An unanswered ping is tracked and bounded

Native Server's pre-checkout ping waits at most one second for the database
and then hands the connection out, so a database stall does not count
against the pool's acquisition deadline (Server #1355). `ping`
(`src/connection/mod.rs`) now registers its reply as pending before it sends
`COM_PING` and removes it once the reply is read, so a ping cancelled before
its reply arrives leaves a pending reply that the connection's next command
drains first instead of misreading it as its own.

`MySqlConnection::bound_unanswered_replies` sets a deadline on the stream
while a reply is pending (`reply_deadline` in `src/connection/stream.rs`;
`src/connection/tls.rs` carries it through the TLS upgrade). Each packet
read races it, the first packet that arrives clears it, and a read that runs
past it fails with an I/O `TimedOut` error, and so does every later read, so the
connection is discarded when it returns to the pool even if the replies turn
up.
Native Server sets 45 seconds after an unanswered ping: a peer lost without
a reset would otherwise hold the request until the operating system gave up
on it. Reads on any other connection are unchanged.

`runtime::mysql::stall_tests::qualification_registration_survives_a_stall_on_an_idle_last_connection`
covers the cancelled ping;
`qualification_a_connection_whose_ping_went_unanswered_fails_within_its_reply_bound`
holds every reply after the ping and requires the statement to fail within
the bound and the connection to be replaced. Remove these changes only when
a reviewed published driver tracks a cancelled ping and lets a caller bound
the wait for a reply, or when the server no longer hands out a connection
whose ping went unanswered.

## Every read can be bounded

Native Server bounds every reply on its runtime pool connections, not only
the first reply after an unanswered ping (Server #1368). A peer that went
silent without a reset would otherwise hold a statement in flight, or the
pool's release ping, until the operating system gave up on it.

`MySqlConnection::set_reply_timeout` (`src/connection/mod.rs`) sets
`reply_timeout` on the stream (`src/connection/stream.rs`;
`src/connection/tls.rs` carries it through the TLS upgrade). While it is
set, each packet read must complete within it; the unanswered-ping
`reply_deadline` still applies, and the earlier of the two wins. A read that
runs past either sets `reply_failed`, and every later read on the connection
fails at once with the same I/O `TimedOut` error, so the pool discards the
connection even if the replies turn up later. With neither set, reads are
unchanged. Native Server sets 45 seconds for statements and 5 seconds for the
session reset and release ping, and lifts it for the namespace delete and
per-run retention prune, which have no row bound. Socket flushes
(`MySqlStream::flush`, also used by `flush_queued`, `wait_until_ready`, and
`send_packet`) share the same bound (`reply_deadline` / `reply_timeout`) so a
large write to a peer that stopped reading also times out, sets `reply_failed`,
and causes the pool to discard the connection (Server #1385).

`runtime::mysql::stall_tests::qualification_a_statement_in_flight_on_a_silent_peer_fails_within_its_reply_bound`,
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
in that transaction went back to the server, about three times per activity
step.

`MySqlRow::with_value` (`src/row.rs`, exported with `MySqlRowValue` from
`src/lib.rs`) returns a copy of a binary-format row, as prepared statements
return, with one column's value replaced. The value is encoded as the server
encodes that column type in a binary result row: a little-endian integer of
the column's width, range-checked for its signedness; string bytes without
their length prefix; or a `DATETIME`/`TIMESTAMP` with its leading length
byte, in the shortest form the server sends. NULL clears the value. The copy
appends the new bytes to a copy of the row's storage and keeps the column
metadata. A text-format row, an unknown column, or a value the column type
cannot hold is an error, and the original row is unchanged. Nothing else in
the driver calls it.

The run snapshot's debug check reads the row again after every patched hit
and compares each decoded column with the copy.
`runtime::mysql::tests::qualification_continuation_v2_transition_state` and
`qualification_v2_step_statements` patch the counter, status and sticky
columns (with sub-second and NULL times) and require the copy to decode as
the server's own row. Remove this change only when a reviewed published
driver offers an equivalent, or when the server no longer patches cached
rows.
