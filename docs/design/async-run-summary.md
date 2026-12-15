# Run summaries after commit

Design for the run-summary track of
[Server #1683](https://github.com/durable-workflow/server/issues/1683),
candidate C of the
[hold-time breakdown](https://github.com/durable-workflow/server/issues/1683#issuecomment-7744106128).
It follows [MySQL group commit](mysql-group-commit.md) and
[Narrowing the native writer lock](writer-lock-narrowing.md). The writer lock
and its invariants are unchanged: this moves one derived projection, the run
summary, out of the locked section.

## Summary

- **What it does.** A transition writes one `dw_run_summary_outbox` row per
  changed run in place of projecting `workflow_run_summaries`. After `COMMIT`,
  a background projector recomputes the same summary outside the writer lock,
  and applies it only while its outbox row is still the run's newest.
- **Why.** The projection is about 7 statements (3.8 ms) per v2 continuation
  and about 7.5% of all writer-lock hold time on MySQL.
- **Switch.** `DW_ASYNC_RUN_SUMMARY`, off by default, read once at startup.
  MySQL, MariaDB and PostgreSQL honour it; SQLite ignores it.
- **Code.** `src/runtime/async_run_summary.rs` (outbox, guard, projector,
  sweep), `Transaction::commit` in `src/runtime/transaction.rs`, and
  `ProjectionMode::Deferred` in `src/runtime/terminal_summary.rs`. Tests are in
  `src/runtime/async_run_summary_tests.rs`.

## What moves, and what stays
`Transaction::commit` currently runs, for each changed run and under the writer lock:
- `order_waits`;
- the barrier fast path, or `project_run_summary`.

The projection is about 7 statements (3.8 ms) per v2 continuation and about 7.5% of all hold time.

With `DW_ASYNC_RUN_SUMMARY=1` on MySQL, MariaDB or PostgreSQL:
- **Stays in the transition:** all authoritative state, and `order_waits`. Keeping it is conservative: the check costs one statement when nothing moved, and the wait positions stay committed with the waits.
- **Replaces the projection:** one `INSERT INTO dw_run_summary_outbox(run_id)` per changed run, in the same transaction. The outbox id is an auto-increment sequence, and it is the run's **summary version**.
- **After `COMMIT`:** the changed runs go to an in-process projector.
- **Projector:** a single background task on the maintenance connection, so it never takes request or probe connections. It drains the queue in batches, one database transaction per batch, outside the writer lock. It recomputes each run's summary with the existing `project_run_summary`, so the stored row is byte-identical to the inline one.
- **Group commit:** a member's outbox rows live in its savepoint. Its runs reach the projector only after the group's `COMMIT`, together with its wakes.
- **SQLite:** ignores the switch. Its `BEGIN IMMEDIATE` would make the projector a second writer, and nothing would be gained.

Expected gain: under the lock, 7 statements and 3.8 ms become 1 INSERT, about 0.5 ms. That is roughly 3 ms (5%) of the v2 continuation hold and about 6% of total hold time. The projection work still runs, off the lock. Runs changed again before the projector reaches them are projected once.

## The per-run guard: apply only the newest version
For each run, the projector does the following in a READ COMMITTED transaction:
1. `V = SELECT MAX(id) FROM dw_run_summary_outbox WHERE run_id=?`. If there is none, the run is already current: skip it.
2. Recompute and write the summary. The INSERT … SELECT reads the run and instance rows. On MySQL, READ COMMITTED makes that a consistent read with no shared locks, so the projector never blocks a writer on `workflow_runs`.
3. Re-read `MAX(id)`. **If it is no longer `V`, roll back this run's savepoint**: a newer transition committed while the projector was reading, and that version's projection supersedes this one.
4. Otherwise run `DELETE FROM dw_run_summary_outbox WHERE run_id=? AND id<=V` and commit.

Why this is correct:
- Every transition that changes a run's summary inputs inserts an outbox row in its own transaction. The row becomes visible exactly when the state does.
- A write that passes step 3 therefore read no state newer than `V`. It also read no state older than `V`, because READ COMMITTED never reads uncommitted rows and `V` was already committed in step 1. So **an applied projection is exactly the state at version `V`.**
- **Out of order:** an older projector that finishes after a newer one finds `MAX(id)` changed (a newer row) or gone (the newer projector deleted rows up to its own version). It rolls back.
- **Concurrent writes:** a newer projector that writes while an older one still holds the summary row waits for the older one's commit or rollback, so the newer state is written last.
- **Writers never wait for the projector.** They don't touch summary or outbox rows in this mode, and outbox inserts take no gap locks at READ COMMITTED.
- **The one shared row:** the `dw_child_summary_*` checkpoint row of a run inside a parallel child group. The summary write's trigger bumps it, so a writer touching that run can wait out one projector commit.
- **Ids never repeat on a live table:** MySQL 8.0, MariaDB 10.2.4+ and PostgreSQL never reuse auto-increment values. The guard compares only against the live maximum, so an id gap is harmless.
- **The barrier fast path is not used.** Its checkpoint proof certifies a summary written in the same transaction as the state, so in this mode the projector never certifies checkpoints. Its own summary write bumps the checkpoint generation, so any earlier certificate fails closed. With the switch off again, the next inline projection certifies afresh.
- **G1, the MySQL upgrade fence:** the projector cannot take the marker row's lock, because that is the writer lock. Instead it re-reads the marker without a lock just before `COMMIT`, and rolls back if `schema-upgrade` has flipped it. Its writes are derived rows, and a new binary re-projects anything left in the outbox.

## Readers while the projection lags
| Reader | Behaviour |
| --- | --- |
| Visibility and list queries (`/workflows`, search attributes, counts) | **Unaffected.** They read `workflow_runs`. The summary is joined only for Waterline-imported runs, which are never projected asynchronously. |
| Run describe (`wait_kind`, `wait_reason`), run observation, history export, run diagnostics, on any node | Wait, bounded at 1 s in all, for the run's projections committed before the read began: first this node's queue, which a waiting reader also starts at once, then any outbox rows another node left for the run. Rows committed after the read began never extend the wait. This gives read-your-writes across nodes. |
| Waterline operator views, Prometheus metrics, the retention pass, an operator's repair pass, a workflow's repair | Wait the same way for every projection committed before the request began. |
| The maintenance loop's own throttled repair pass, and anything reading the table directly | See the last applied projection, never a mixed or older one (the guard). The loop's pass does not wait, so timers are not held up. |
| Retention planning | Selects closed runs from the summary after the wait above. A run is reported closed only after it closed. |
| Repair | Uses the summary only to pick candidates, and re-projects inline before it acts, as today. |

A projection that cannot finish within the bound (a node that crashed with rows in the outbox, or a fan-out of a hundred children projected at once) leaves the reader with the last applied summary, and the sweep repairs it.

**Worst-case staleness:**
- **Normal operation:** the projector lets queued runs gather for up to 100 ms, then projects them in one transaction, plus at most one maintenance turn holding the maintenance connection. A reader on the committing node ends the gathering at once. Gathering lets one projector commit serve several transitions: on a busy node the projector otherwise commits about once per transition, and each of its commits competes with the writers' commits for the log fsync.
- **A projector error** (deadlock, failover): the outbox rows stay, and the repair sweep picks them up at its next pass, within 15 s.
- **A crash:**
  - on a single node, until restart, whose first maintenance tick sweeps everything;
  - with several nodes, at most two sweep intervals (30 s) on a surviving node.

## Repair: a crash between the transition commit and the projection
The outbox row commits with the transition, so the pending work is durable.

The maintenance ticker runs a sweep. Projection in the sweep uses the same guard, so a sweep racing a live projector is harmless.
- **When:** on the first tick after start, then every 15 s while the switch is on.
- **What:** `SELECT run_id FROM dw_run_summary_outbox WHERE id <= <the highest id the previous sweep saw> ORDER BY id LIMIT 256`. Only rows that survived a whole interval are taken, so the sweep doesn't duplicate the live projector's work. The first sweep takes everything.
- **With the switch off:** the startup sweep still drains leftovers from an earlier "on" period.
- **A deleted run:** the projector removes its summary and outbox rows, so namespace cleanup and retention need no new step.

## Switch and rollout
- **`DW_ASYNC_RUN_SUMMARY`:** `1` or `true` turns it on. It is read once, listed in the config audit as honoured, and documented in the server reference. It is default off.
- **Schema:** one new native table, `dw_run_summary_outbox(id, run_id)` with an index on `(run_id, id)`, on all four schema families, so the switch can change without a migration.
- **CI:** all four databases with the switch off, plus the MySQL 8.0 execution cell with it on, beside the 8.4 group-commit cell.

## Tests
1. **Equivalence:** after each transition of a scenario, the async summary is byte-identical (`projection_snapshot`) to the inline projection of the same state.
2. **Crash between commit and projection:** commit with the projector held off. The summary is stale and the outbox row is present. A fresh store's startup sweep repairs it and empties the outbox.
3. **Out of order:**
   - Projector P1 reads version 1 and pauses before its write (test gate).
   - A transition commits version 2, and P2 projects it.
   - P1 resumes. Its write must be discarded, and the summary keeps version 2's history count.
4. **Broken guard:** the same scenario with the step-3 check disabled must end with the stale count, so the test is shown to catch a broken guard.

5. **Projector:** the live projector drains the queue, alone and after a
   group commit, and readers on the committing node see the settled summary.

All five run as MySQL, MariaDB and PostgreSQL qualifications
(`qualification_async_run_summary`). Equivalence, repair and the projector
also run on SQLite with the store forced into deferred mode. The MySQL 8.0
execution cell in CI runs every native test with the switch on.
