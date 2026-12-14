# MySQL group commit

Design for the group-commit track of
[Server #1683](https://github.com/durable-workflow/server/issues/1683). It
follows [Narrowing the native writer lock](writer-lock-narrowing.md), whose
per-instance option (H) was measured slower on the benchmark target and
stopped for #1683. Group commit keeps the global writer lock and every
invariant that the lock guarantees. It changes how many transitions share one
`COMMIT`.

## Summary

- **What it does.** On MySQL and MariaDB, a transition that reaches the head
  of the writer FIFO takes the transitions already queued directly behind it,
  up to four in all, as long as they can join. All of them run in one
  database transaction, under one writer-lock statement. Each one runs in its
  own `SAVEPOINT`, and they share a single `COMMIT` and its fsyncs.
- **Why.** On MySQL the writer lock is held through `COMMIT`, so both binlog
  fsyncs are serialized. In the 2026-12-13 race, 47.4 s of the 47.4 s of
  InnoDB row-lock wait was queueing on the lock row, and `COMMIT` averaged
  2.9 ms. Grouping divides the commits without adding CPU.
- **Evidence so far.** The experiment grouped only v2 activity continuations
  (`experiment/1683-group-commit`, `45d826e7`). Run 49240102931 on
  `vhp-2c-4gb-amd` measured five-steps wall time 0.948× and p95 0.943×, with
  about 60% fewer commits and about 4% less target CPU. five-local-steps has no
  v2 continuations, so nothing was grouped there.
- **Switch.** `DW_MYSQL_GROUP_COMMIT`, off by default, read once at startup.
  PostgreSQL and SQLite ignore it.
- **Default-flip gate.** At least 10% lower wall time and no CPU increase on
  both plans, including the CPU-bound `vhp-1c-2gb-amd`.

## Which commits can join a group

A transition can join a group only if all of these hold:

1. **Its staging runs entirely on the transaction it is given.** Its reads and
   writes go through that transaction, not through other pool connections.
   A pool read would not see the uncommitted writes of earlier members, so it
   would see a state that serial execution never shows.
2. **It commits once, at the end, and does nothing after commit except build
   its answer.** Waiting for a carried poll after commit is allowed, because
   that wait happens after the group commit.
3. **It does not start a second transition**, either with `begin()` or on a
   probe connection.
4. **It needs no external payload I/O inside the transaction**: no payload
   bucket claims and no blob transfer.
5. **Running it again after a rollback is safe.** This is needed for the
   retry described under [Failure isolation](#failure-isolation).

| Commit | Joins | Notes |
| --- | --- | --- |
| v2 activity continuation (activity result plus the next workflow task's commands) | **Yes** | Already staged on a caller-owned transaction in the experiment. Most of five-steps. |
| Workflow-task completion, including its carried activity and workflow polls | **Yes**, unless it is a cancellation-scope checkpoint or carries external payloads | `complete_or_checkpoint_in` already accepts a caller's transaction. A new grouped mode keeps the ordinary semantics: deadline close, timeout cleanup and SDK behavior flags. The nested v2 mode refuses or skips those. The first turn of every five-steps workflow, and every turn of five-local-steps. |
| Local-activity markers (`record_local_activity`) | **Yes**, as part of the workflow-task completion that carries them | Their guards, normalization and writes all use the completion's transaction. The exception text is encoded before the transaction. |
| Activity completion (v1, plain) | **Yes**, without a v1 continuation prefix or external result | `complete_activity_in` already works on a caller's transaction. |
| History appends | **Only inside a member above** | Appends allocate with `last_history_sequence = last_history_sequence + n` through the group's transaction, so two members on one run see each other's allocation. Sequences stay gap-free (R1 in the inventory). Standalone appends (signals, updates, cancels) stay exclusive for now. They are rare in both workloads. |
| Timer fires | **No** | `fire_due_timers` already fires up to 50 timers in one background transaction, which is a group commit of its own. Keeping it exclusive keeps background work from delaying request replies. |
| Starts, claims and poll binding, registration, namespace delete, maintenance, upgrade | **No (barriers)** | Claims run on budgeted probe connections and may hold polls. Registration releases an unknown set of leases (W1). The others are rare or need the exclusive section. Starts could join later. There is one per workflow, and a measurement should come first. |

A member that turns out to need its own transition, because it reaches
`begin()` or a probe connection, is rolled back to its savepoint and retried
alone. Its store refuses every transition of its own.

**Pool-read audit.** In debug and test builds, a member's store uses an audit
pool whose first connection panics. Every grouped path in the execution suite
and the qualifications therefore proves rule 1. Release builds use the
ordinary pool.

The audit's first finding was in the v2 path that the paid experiment
measured. The nested workflow-task completion admitted its carried activity
poll with two pool reads while it held the writer lock:
`refuse_draining_worker` and `admit_carried_worker_poll`.

A joinable turn now admits its carried polls before it queues, as an ordinary
workflow-task completion always has. The claim inside the transaction still
re-checks the admitted fence (W5), so admission outside the lock stays safe.
A turn whose carriers cannot be admitted takes the ordinary path instead,
which refuses in the usual order.

**A lone turn.** A turn that finds nobody behind it runs the ordinary
transition, unchanged, on the queue position it won. It has no savepoint and
no extra statement. Its carriers were already admitted.

## Window, size and admission

- **No linger.** The leader takes only members that are already queued when
  it reaches the head of the queue. It never waits for more. An idle server
  commits each transition alone with no added latency. Under load, the queue
  that the writer lock already builds supplies the group.
- **At most 4 members.** That is the size the experiment measured; its
  distribution was about 25/33/17/25% across one to four members. Each member
  keeps its own structural limits (history events, rows, bytes), so a group
  writes at most four transitions' worth of rows.
- **Same namespace.** A group shares one namespace store. The benchmark uses
  one namespace, and namespaces rarely interleave in a single queue.

## Fairness and FIFO admission

- **One queue.** Every writer in the process, grouped or exclusive, enters a
  single FIFO queue. The queue replaces the transition mutex while the switch
  is on.
- **The head is the leader.** It takes only the *contiguous* run of joinable
  members directly behind it. An exclusive writer is a barrier: nothing behind
  it is pulled ahead of it, so no transition is overtaken. A group runs its
  members in queue order.
- **Deadlines still apply.** The 30 s transition-queue deadline still applies
  to every entry. An entry whose deadline has passed, or whose client has gone
  (its reply channel is closed), is never joined. It leaves the queue as it
  does today.
- **Retries keep their place.** A member that must be retried alone is put
  back directly behind the leader, ahead of everything that queued after the
  group. It does not go to the back.

## Failure isolation

**Each member gets a `SAVEPOINT`.** Rules for a member that fails:

- **A refusal or error.** This includes a lease or fence refusal, a
  validation error, a duplicate key, or a meter refusal. The member is rolled
  back to its savepoint, and its answer is its own error. The other members
  are unaffected.
- **Commit-then-refuse paths.** One example is `close_expired_run`: it closes a
  run past its deadline, then answers `409`. The member releases its
  savepoint, so its writes join the group, and it keeps its refusal as its
  answer.
- **A member that needs its own transition** is rolled back to its savepoint
  and retried alone right after the group. It keeps its queue position: its
  retry is queued directly behind the group before the group's `COMMIT`
  gives up the head of the queue.

**A lost group.** The group is lost if any of these happens:

- the savepoint rollback itself fails;
- the error invalidates the whole transaction: a lost connection, a MySQL
  deadlock rollback (1213), or a lock-wait timeout (1205) with
  `innodb_rollback_on_timeout`;
- a later statement on the group fails.

The leader then rolls the group back. `COMMIT` was never sent, so nothing in
the group is durable. Every unanswered member, including the one that failed,
is retried alone, once, in queue order, each in its own transaction.

**Why a retry is safe.**

- Every grouped kind decides on state read inside its own transaction.
- Completions and continuations are idempotent through their receipts
  (`dw_task_completions`, the v2 receipt hash).
- The rolled-back group left no trace.

**A failed `COMMIT` is ambiguous.** Every member with writes is answered
`storage_unavailable`, exactly as a single transition whose `COMMIT` fails.
The server does not retry: the client's retry replays from the receipt if the
commit landed.

**When an answer stands alone.** A member keeps its own answer whatever
happens to the group only if both of these hold:

- it wrote nothing;
- no earlier member had released writes when it ran.

A later member reads the earlier members' uncommitted writes, and in series
it would have run after their commit. For example, the exact repeat of a
completion replays the receipt an earlier member just wrote. If the group then
fails, that replay would describe a write that never happened.

So a dependent member is treated like a member with writes: answered
`storage_unavailable` after a failed `COMMIT`, or retried alone after a lost
group.

## Fencing and lease checks per member

Every member runs its complete guard set inside its savepoint, on the group's
transaction:

- task lease owner, attempt and expiry (R4);
- registration token and poll fence (W2, W5);
- run status (R2);
- the v2 prefix proof (R5);
- the history meter.

These rules make the group's view match serial execution:

- **Earlier members are visible.** Members see the writes of earlier members
  in the same transaction. A member's checks therefore see exactly what a
  serial transition would see after the earlier members committed. Two
  members that race for one task or one run resolve as they would in series:
  the second sees the first's lease change or completion, and is refused or
  replayed.
- **The upgrade fence covers the whole group.** The fence (G1) is the
  writer-lock row, taken once by the group and held through `COMMIT`.
  `schema-upgrade` waits for the whole group, as it waits for one transition
  today.
- **The snapshot is shared.** Under MySQL `REPEATABLE READ`, the group's read
  view is fixed at its first nonlocking read. Every locked writer, on any
  node, is excluded for the whole group. So the only rows a later member can
  see stale are rows written outside the writer lock. A single transition has
  the same exposure today, over a window at most four transitions long.
- **Snapshots stay per member.** Each member has its own run snapshot, so a
  snapshot never outlives the member that seeded it.

## Wake ordering for history readers

Members publish nothing themselves. Their commit is a `RELEASE SAVEPOINT`, and
their wakes go to the leader. After `COMMIT` returns, the leader:

1. publishes one history wake per changed run (#1798). Each wake carries the
   run's newest allocated history sequence, taken as the maximum across the
   members;
2. notifies task waiters once;
3. answers the members in queue order.

A held history poll is therefore never told about a sequence that is not
durable. A worker that gets its answer and reads history at once sees its own
writes. If the group is rolled back or `COMMIT` fails, nothing is published.

## Backends

- **MySQL and MariaDB.** On. Both use the same `MySql` store, the same
  lock-row statement and savepoints.
- **PostgreSQL.** Off. Its advisory writer lock is also held through `COMMIT`,
  so grouping could help. But the paired harness measures MySQL only, and
  savepoints cost PostgreSQL more: each opens a subtransaction. Enabling it
  needs its own measurement.
- **SQLite.** Out of scope. `BEGIN IMMEDIATE` already serializes in process,
  and there is no network round trip to save.

## Operator metric

`GET /api/system/operator-metrics` (namespace scoped) reports:

```json
"group_commit": {
  "enabled": true,
  "max_members": 4,
  "commits_by_members_1_to_4": [n1, n2, n3, n4],
  "members_retried_alone": 0,
  "groups_rolled_back": 0
}
```

`commits_by_members_1_to_4[k]` counts the durable commits that carried `k+1`
joinable turns with writes. A joinable turn that ran alone, as a lone turn or
a retry, counts as a commit of one. The block is present only while the
switch is on, so its absence also tells an operator that grouping is off. The
paired harness reads `group_commit.commits_by_members_1_to_4`, and it refuses
a baseline slot that reports the block or a variant slot that lacks it.

## Qualification

- **Execution suite.** `tests/execution` runs on SQLite, PostgreSQL, MySQL and
  MariaDB with the switch on and off. On PostgreSQL and SQLite the switch must
  be inert. In CI, the MySQL 8.4 cell of `shared-server-fixtures.yml` runs
  every native test and source qualification with the switch on. MySQL 8.0 and
  MariaDB 10.11 keep it off.
- **Source qualifications on MySQL and MariaDB:**
  - a member refusal does not affect the others;
  - a lost group retries every member alone;
  - a member needing its own transition is retried alone in position;
  - a failed `COMMIT` answers only members with writes, with
    `storage_unavailable`;
  - replies and wakes wait for `COMMIT`, and wake sequences are the per-run
    maximum;
  - two members on one task or run resolve as in series;
  - FIFO order, barriers, deadlines and closed clients.
- **Mutations:** removing the savepoint isolation, answering before commit,
  skipping a member's lease check, publishing wakes per member, and admitting
  past a barrier. Each one must fail a test.
- **Regression corpus.** `validate-regression-corpus.py` must pass.
- **Measurement.** One paid `group_commit_abba` run per plan, with
  `server_ref` set to the main commit that contains the switch.

## Rollout

1. This document.
2. **Implementation, default off.** It adds the switch, the queue, the grouped
   kinds, the metric, the harness rename, the env audit entry and the server
   reference entry.
3. **Measure, then decide.**
   - If the gate passes on both plans, a separate PR turns the default on, and
     its release note says how to turn it off.
   - Otherwise it stays off, and the server reference says when to turn it on.
     The likely case is a MySQL deployment whose commits are slow (network
     storage, `sync_binlog=1` on slow disks) and whose workers keep the queue
     non-empty.

## Decision: off by default

The paid A/B/B/A run on main
([run 49345219732](https://github.com/durable-workflow/server/actions/runs/49345219732),
Native `ae576286`) used `vhp-2c-4gb-amd`, an AMD EPYC-Rome target, MySQL 8.0.46,
and 3 reps of 200 workflows in each of the four slots:

| Workload | Wall, baseline → group commit | p95 workflow | Target CPU-seconds per rep | Commits by members (two batch slots) |
| --- | --- | --- | --- | --- |
| five-steps | 98.92 → 96.86 s (**0.979**) | 87.0 → 83.7 s (0.961) | 130.2 → 126.1 (−3%) | [595, 383, 301, 334], [476, 445, 286, 344] |
| five-local-steps | 23.65 → 21.51 s (**0.910**) | 15.1 → 14.2 s (0.936) | 30.9 → 29.6 (−4%) | [202, 113, 48, 7], [188, 102, 48, 16] |

**Why it stays off:**
- It never costs CPU, and both workloads now group. five-local-steps grouped
  nothing in the v2-only experiment.
- The gate is a 10% wall-time gain on both plans. five-steps gained 2% and
  five-local-steps 9%.
- The one-core plan cannot be measured: the paired harness accepts only the
  reviewed two-core MySQL workload.

**When to turn it on.** Use it on a MySQL or MariaDB deployment where both of
these hold:
- each `COMMIT` is slow, for example on network storage, with `sync_binlog=1`
  on slow disks, or with semi-synchronous replication;
- workers keep the writer queue busy, with many concurrent workflow-task and
  activity completions.

Then check `group_commit.commits_by_members_1_to_4` in operator metrics:
- If most commits carry one turn, the queue is rarely contended. Grouping does
  not help there, so turn it off.
- `groups_rolled_back` and `members_retried_alone` should stay near zero. If
  they don't, a member kind is reaching transitions of its own; report it.

**Rollback** is unsetting `DW_MYSQL_GROUP_COMMIT` and restarting. There is no
schema change, and histories are identical, because each member is the same
transition that would otherwise have run alone.
