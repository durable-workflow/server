# Narrowing the native writer lock

Design proposal for [Server #1683](https://github.com/durable-workflow/server/issues/1683).
Analysis only: nothing here changes production code. Source references are to
`src/runtime/` at `f085a99c` unless a path says otherwise. It builds on
[native transition locking](../rust-server-transition-locking.md), which
sketched instance locks for #325, and on three measured experiments since:
#1454 (commit grouping), #1488/#1489 (scoped writers) and #1502 (fewer reads).

**Update, 2026-12-14.** Measured on the ported prototypes, per-instance
locking (H) was 12.9% slower on `vhp-2c-4gb-amd` and used 15% more CPU, so H
stops for #1683. Group commit was 5.2% faster with 4% less CPU and became the
implementation track: see [MySQL group commit](mysql-group-commit.md).

## Summary

- The global writer lock currently guarantees **54 invariants**. Fourteen
  are partly backed by a database constraint, which turns a race into an
  error rather than the correct answer. The rest are check-then-write
  sequences that are correct only because no other writer runs between the
  check and the write.
- The riskiest invariants to move are:
  - parent-close policies against a child's own close (X4 against X1);
  - sibling cancellation in parallel groups (X5);
  - matching, which reads a candidate and then leases with
    `UPDATE … WHERE id=?` and no guard (Q2);
  - the v2 continuation prefix proof (R5);
  - the MySQL upgrade fence, which is the same row lock (G1).
- **Recommendation.** Ship the per-transaction run snapshot and read reduction
  first (option B). It is independent of locking, helps every backend, and on
  the issue's numbers is worth about 8-14% of race time. Then build
  per-workflow-instance locking with a small shared-mode global section
  (option H) behind `DW_TRANSITION_LOCKING`, with the global lock as the
  default.
- Option H is worth 15-30% on a slow-fsync host. On the 2-vCPU benchmark
  target it is worth about 0-10% unless a measurement shows CPU headroom that
  the evidence so far says is not there. Neither option alone closes the 43%
  gap to Temporal. See [Expected gain](#expected-gain).

## Contents

1. [The lock today](#the-lock-today)
2. [Invariant inventory](#invariant-inventory)
3. [Candidate granularities](#candidate-granularities)
4. [The recommended locking design (H)](#the-recommended-locking-design-h)
5. [Statement reduction: the run snapshot (B)](#statement-reduction-the-run-snapshot-b)
6. [Expected gain](#expected-gain)
7. [Rollout](#rollout)
8. [Recommendation](#recommendation)

## The lock today

Every write transition calls `Store::begin()` or `Store::begin_on()`
(`store.rs:615-656`). A transition takes two locks in order:

1. **The process FIFO.** `transitions: Arc<Mutex<()>>` (`store.rs:210`) is
   shared by every namespace store (`in_namespace`, `store.rs:463-466`) and by
   the maintenance store (`for_maintenance`, `store.rs:574-580`). The wait is
   bounded by `transition_queue_deadline`, 30 s (`store.rs:600-613`).
   Background transitions also take `transition_slot = Semaphore(1)`
   (`store.rs:450`, `queue_budgeted_transition` at `store.rs:636-644`).
2. **The database lock**, which serialises across processes and nodes:

| Backend | Statement | Where |
| --- | --- | --- |
| MySQL, MariaDB | `SELECT engine FROM dw_server_schema WHERE engine='rust-development' AND version=… FOR UPDATE` | `backend.rs:1147-1155`, `mysql_ownership_lock` at `backend.rs:1390-1393` |
| PostgreSQL | `BEGIN; SELECT pg_advisory_xact_lock(4924501473315676163)` | `backend.rs:824-832` |
| SQLite | `BEGIN IMMEDIATE` | `backend.rs:698-703` |

`Transaction::commit` (`transaction.rs:286-317`) runs `order_waits` and
`project_run_summary` for every changed run, still under both locks. It then
releases the process FIFO before the database commit on MySQL and PostgreSQL
(`COMMIT_HANDOFF`, `backend.rs:743`, `backend.rs:876`). The database lock is
held through the commit, so on MySQL both fsyncs of the binlog two-phase
commit happen inside it.

Read-only work does not take the lock (`begin_read`, `begin_repeatable_read`,
`store.rs:658-685`), and nor do held polls between probes. Contracts and docs
that state a guarantee in terms of this lock:

- `docs/contracts/activity-workflow-continuation-v2.md:233-303, 509, 581`
- `docs/contracts/task-queue-activity-dispatch-pause.md:87-89`
- `docs/contracts/task-delivery-offers.md:100-104, 157`
- `docs/contracts/timed-condition-waits.md:18`
- `docs/server-reference.md:1634-1641` (token rotation)
- `docs/native-crate.md:487-490, 810-812`
- the retired port log, Server #325 (service admission, bridge dedup)
- `lease_credentials.rs:10-18`
- `service_calls.rs:46-48`
- `children.rs:733-736` (all-groups barrier)
- `workflow_import.rs:1424`

### What has been measured since #325

| Experiment | Change | Result on `vhp-2c-4gb-amd`, MySQL TLS, default durability |
| --- | --- | --- |
| #1454 / #1463 | Group up to N v2 results per commit, still under the lock | Commits fell from 3,000 to about 1,270; wall time improved 3.15%, inside noise. Not shipped. |
| #1488 / #1489 | Up to 2 "scoped" writers on independent root instances, with a shared/exclusive fence; v2 continuations only (90.6% coverage) | Wall time **8.71% slower**. Not shipped. |
| #1502 / #1503-#1504 | Fold 7 terminal-completion reads into 1 | No measurable change (+1.7%, inside noise). Reverted. |
| #1712 | `REPLACE` to upsert for the MySQL summary | About 2% on the lab host, inside noise. Merged. |

These results constrain the design, as follows:

- **Little room on fsync for this benchmark.** Cutting commits by 58% bought
  about 3%, so fsync is a small share of the Vultr target's time. On the lab
  host, which fsyncs at about 6 ms per write, it is about 40% of a
  continuation's hold.
- **Why #1489 was slower.** It left starts, first claims, poll binding,
  timers and every non-v2 path on the exclusive fence. About half of all
  transactions were exclusive, and each one had to drain every scoped writer
  first. In a FIFO that alternates the two kinds, the chance of two scoped
  writers being adjacent is low, so real overlap was small. Meanwhile every
  scoped attempt paid about 5 extra statements (pre-read, shared fence,
  registration `FOR UPDATE`, instance `FOR UPDATE`, eligibility join;
  `scoped_transitions.rs` at `cab76acf`). **A hybrid only pays off if the
  exclusive section is rare and the lock costs no extra round trips.**
- **The target looks CPU-bound.** The same primary-key lookup takes 57 µs on
  an idle server and 174 µs under load (#1683). Two-thirds of each statement
  is then waiting for a CPU, so the 2-vCPU target appears saturated during
  the race. Overlapping writers cannot create CPU. This is the main reason
  the gain estimate for lock narrowing on the benchmark is low.
- **Small read reductions cannot be measured.** Seven reads are about 3% of
  hold time, below the campaign noise band. Read reduction has to land as one
  bundle to be measurable.

## Invariant inventory

Each entry gives the invariant, where the code relies on it, what backs it
other than the lock, and the narrowest key that would preserve it. "Lock
only" means no constraint or compare-and-set backs it today.

### Global (G)

| ID | Invariant | Where | Backing | Key needed |
| --- | --- | --- | --- | --- |
| G1 | **MySQL schema-version and upgrade fence.** Every writer locks the marker row with the binary's version. `schema-upgrade` flips the marker to `rust-upgrading` with an UPDATE that waits for every in-flight writer, and later writers fail on the missing row. Trigger repair uses the same fence. | `backend.rs:1390-1393`; `mysql.rs:2786-2789`, `2862-2873`, `2992-3001`; `mysql.rs:2614-2645` | Lock only. PostgreSQL and SQLite fence upgrades with DDL locks and a separate key (`postgres.rs:1130-1145`). | Global, **shared** for transitions, exclusive for upgrade |
| G2 | **Fair FIFO progress.** Transitions run in arrival order within a 30 s deadline; one write connection per process; background transitions never starve held-poll connections. | `store.rs:210`, `450`, `593-644`; `docs/server-reference.md:2995-3015` | In-process mutex | Per key plus a writer-concurrency limit |
| G3 | Query-receipt expiry watermark, per-minute expiry pages and the 3.0.1 cutover marker are read-modify-write rows shared by every namespace | `queries.rs:24-28`, `565-645`, `654-695`; reached from enqueue (`:821`), claim (`:1518`) and queue describe (`task_queues.rs:729`) | Primary key only | Global "query sweep" key, or partition the rows by namespace |
| G4 | Task-offer key `receipts` counter: +1 on every offer acceptance, −1 on review | `task_offer_key_usage.rs:268-278`; `task_delivery_receipts.rs:189-205`, `312` | Lock only (JSON read-modify-write) | Atomic `receipts=receipts+1` column, or a per-issuer key |
| G5 | Payload object-lock buckets are initialised count-then-insert | `external_registry.rs:115-139` (the comment names the engine lock) | Primary key turns the race into an error | `INSERT … ON CONFLICT DO NOTHING` |
| G6 | Backup hold row `id=1`, count-then-insert | `backup_hold.rs:281-292` | Primary key | Upsert, as G5 |
| G7 | Cross-namespace sweeps inside ordinary transitions: poll receipts on every claim, service counter expiry, offer receipt review | `store.rs:3814`, `poll_sweeps.rs:81-90`; `service_calls.rs:1599` | Idempotent deletes by key | Move to maintenance. Under MySQL REPEATABLE READ their range deletes take next-key locks across namespaces. |

### Namespace (N)

| ID | Invariant | Where | Backing | Key needed |
| --- | --- | --- | --- | --- |
| N1 | Namespace delete removes every owned row and leaves no orphans; writers relying on "the namespace exists" see it before or after | `namespace_cleanup.rs:239-276`; `staged_patch_rollouts.rs:151-158` | Lock only (no foreign keys) | Namespace, shared for writes and exclusive for delete |
| N2 | Search-attribute count limit (count-then-insert) | `search_attributes.rs:221-246` | Unique name only, so the limit is lock-only | Namespace |
| N3 | External payload quota (objects and bytes) | `external_registry.rs:368-405` | Already takes `UPDATE workflow_namespaces SET name=name` | Namespace (exists) |
| N4 | Query open set per namespace: at most 64 entries and 16 pending | `queries.rs:20-23`, `529-537`, `547-559`, `821-829` | Primary key only; update-then-insert | Namespace "query" key |
| N5 | Service admission counters (rate and concurrency), written DELETE-then-INSERT | `service_calls.rs:46-48`, `425-428`, `548-552`, `1569-1600`; the retired port log, Server #325 | Primary key | Boundary key (caller namespace, target namespace, endpoint, operation), or an atomic upsert |

### Task queue (Q)

| ID | Invariant | Where | Backing | Key needed |
| --- | --- | --- | --- | --- |
| Q1 | A claim commits either before an activity-dispatch pause or after it, never across it | `store.rs:3862-3866`; `task_queue_pauses.rs:38`, `134-180`; contract `:87-89` | Lock only | Queue: shared for claims, exclusive for pause and resume |
| Q2 | **Matching: one claimer per task.** Candidates come from a plain read; the lease is `UPDATE workflow_tasks … WHERE id=$11` with no status, attempt or lease guard. | `store.rs:3880-3900`, `4160`; candidate SQL `backend.rs:846-865` | **Lock only.** The runtime has no `SKIP LOCKED` and no compare-and-set on leases. | Compare-and-set on (status, attempt, lease), plus a try-lock on the candidate's instance |
| Q3 | Same-run workflow-task fence: no workflow task is claimable while another of its run holds a live lease (#1282) | `backend.rs:846-858` (`NOT EXISTS` in candidate SQL); commit `0ad48fa3` | Lock only | Instance of the candidate |
| Q4 | Staged-patch activation requires every live worker in the queue's cohort to be ready, so it races registration | `staged_patch_rollouts.rs:140-195` | Primary key | Queue, also taken by registration |
| Q5 | Build retirement and drain count live work, then write `drained` (phantom read) | `retirement.rs:211-218`, `402-425`; `deployments.rs:577-603` | Lock only | Queue and build; taken shared by start, continue-as-new and child start on that queue |
| Q6 | Workflow and update-validation kind cursor | `update_validation.rs:1512-1520`; `backend.rs:403`, `1010` | Row-lock upsert already | Queue (already correct) |

### Worker and poll binding (W)

| ID | Invariant | Where | Backing | Key needed |
| --- | --- | --- | --- | --- |
| W1 | **Registration rotates the token and takes back the leases** the replaced process held: workflow tasks, unadmitted activity deliveries, validations and sticky runs. Started activity attempts keep theirs (Server #2033). That is an unknown set of runs. | `store.rs:2719-2798` (bulk UPDATEs at `2753-2768`); `docs/server-reference.md:1634-1641` | Lock only | Worker, exclusive |
| W2 | A lease request checks the current token with a plain read, in the transaction that changes the lease | `lease_credentials.rs:10-18`, `39`, `140`, `169` | Lock only; no unique "one active incarnation" | Worker, shared |
| W3 | Fenced and admin deregistration | `worker_incarnations.rs:310-370`, `488-520`; `store.rs:2818-2860` | Lock only | Worker, exclusive |
| W4 | Registration expiry deletes only workers with no live lease | `worker_management.rs:822-843` | Lock only | Worker, exclusive (claims take it shared) |
| W5 | The poll fence's registration snapshot must still match inside the claim | `worker_poll_fence.rs:269`, `282`, `299`; `store.rs:3800-3812` | Lock only | Worker, shared |
| W6 | A carried claim checks the worker's occupied workflow and activity slots across runs | `carried_polls.rs:208-216`, `311-322` | Lock only | Worker. #1488 found two scoped attempts from one worker must serialise here. |
| W7 | Session caps: held sessions ≤ `max_concurrent_worker_sessions`, and running activities per session ≤ `max_concurrent_activities` | `worker_sessions.rs:36`, `527`, `589`, `624`, `661`, `766` | Unique session id only | Worker, and session row |
| W8 | A newer query poll from a worker ends the older one | `query_poll_requests.rs:1-21`, `112-122` | Primary key | Worker |
| W9 | Poll receipts and workflow poll binding replay exactly. The binding row-locks with an upsert, but the pair read after it is plain, and on MySQL REPEATABLE READ it can miss a concurrent duplicate's answer. | `store.rs:3838`; `workflow_poll_requests.rs:170-174`, `326-336`; `backend.rs:400`, `1008` | Primary key on (namespace, worker, kind, request) | Worker, or a locking read |
| W10 | Completions overwrite the worker registration's `process_metrics`, making it a hot row for each worker | `local_activities.rs:1106` | — | Worker (last-writer-wins is acceptable) |

### Instance and run (R)

| ID | Invariant | Where | Backing | Key needed |
| --- | --- | --- | --- | --- |
| R1 | History sequences are gap-free and append-only. The normal path is an atomic `x=x+n`; the fallback is a read followed by an absolute write. | `store.rs:7189-7261`, fallback `7263-7279`; `backend.rs:301`, `520`, `879` | `UNIQUE (workflow_run_id, sequence)` (MySQL `0003_full_schema.sql:356`) | Instance (the fallback must use `x=x+1`) |
| R2 | A run closes once. Status is read by `active_run`, then written `WHERE id=?`. | read `store.rs:6936-6946`; writes `cancellation.rs:362`, `599`; `workflow_failures.rs:219`; `continuations.rs:555`; `cooperative.rs:1359`; `store.rs:5577`; `children.rs:495`. Only `store.rs:5644` is compare-and-set. | Lock only | Instance |
| R3 | At most one open (ready or leased) workflow task per run, enforced by `COUNT(*)` then insert | `store.rs:2266`, `4833`; `updates.rs:798`; `cooperative.rs:691`, `1434`, `1605`; `timeout_cleanup.rs:469`; `child_cancellation.rs:623` | Lock only; no unique index on `workflow_tasks` | Instance (a generated-column unique guard would back it) |
| R4 | Lease, attempt and heartbeat fencing: a plain read, a check in Rust, then `WHERE id=?`. A stale attempt or heartbeat cannot win after a reclaim. | fences `store.rs:6720-6770`, `6886-6905`; writes `store.rs:4589`, `4815`, `4903`, `6401`, `6542`, `6577`; `activity_heartbeats.rs:339-357`; `activity_lease_renewal.rs:133`; `activity_deliveries.rs:205`, `259` | Lock only, except attempt start (`UNIQUE (activity_execution_id, attempt_number)`) | Instance, plus compare-and-set |
| R5 | **v2 continuation prefix proof.** `last_history_sequence == through` is read, and "no other writer can append between the proof and the append". | `continuation_v2.rs:212-221`; legacy `continuation.rs:386-395`; contract `:263-303` | Lock only (the check at `continuation_v2.rs:390` is debug-only) | Instance |
| R6 | Per-run command counters: `last_command_sequence`; child-call sequence as `MAX(sequence)+1` | `store.rs:16`, `1069`, `1094`, `1680`, `1940`; `updates.rs:826`, `1136` | Non-unique index only (activities and timers have unique (run, sequence)) | Instance |
| R7 | Per-instance counters: `last_message_sequence`, `run_count` | `store.rs:1462`, `1500`, `1945`; `updates.rs:831`, `1141`; `continuations.rs:518` | `run_count` has `UNIQUE (workflow_instance_id, run_number)`; message sequence is lock only | Instance |
| R8 | Request-ID deduplication returns the stored answer, not an error | `store.rs:1823-1850` | `UNIQUE (workflow_instance_id, command_type, request_id)`. A race returns a unique violation, and a legacy key and a token key for one request do not collide. | Instance |
| R9 | Commit-time projection: wait order, run summary, barrier fast path | `transaction.rs:290-317`; `wait_projection.rs:24-56`; `terminal_summary.rs:56-205`, `432-440`; `child_summary.rs:16-30`, `396-416`; triggers `mysql_checkpoint_catalog.rs:101`, `252-284` | Generation counters are **per run** (primary key `run_id`), not a global hot row; the fast path fails closed | Instance (all touched runs) |
| R10 | **Workflow-ID reservation.** One instance per workflow ID across all namespaces (`workflow_instances` primary key is `id` alone), with `workflow_id_reserved_in_namespace` rather than a raw key error | `store.rs:832-838`, `909`; `children.rs:422`; `signal_with_start.rs:205-289`; `waterline_import.rs:1041-1053` | Primary key, but only `children.rs:422` maps the violation | Workflow ID (must cover rows that do not exist yet) |
| R11 | Redrive and import judge the instance under one serial view ("Write transitions are serialized, so this judgement holds") | `redrive.rs:133-152`, `277-340`; `workflow_import.rs:1423-1424`, `1700-1711`, `2050-2093` | Lock only | Instance (plus linked instances for import) |
| R12 | Timer, cooperative-deadline and timeout-cleanup firing see each run's current state when they fire | `store.rs:6460-6475` (50 timers, one transaction); `cooperative.rs:21`, `1388-1400`; `timeout_cleanup.rs:488-508` | Lock only | One transaction per run. Note: `expire_cooperative_deadlines` reads its batch once and `finish_root_cancellation` (`cooperative.rs:1251-1271`) does not re-check status, which looks like a latent double close if a parent earlier in the batch closes a child later in it. Unverified. |

### Cross-instance (X)

| ID | Operation | Instances written | Known before the first read? | Where |
| --- | --- | --- | --- | --- |
| X1 | **Child close writes the parent**: call row, history, task and waits; the all-groups barrier decides from every committed sibling call | C, P | Yes. P comes from the immutable link. | `children.rs:552-790`, barrier `729-739`; callers `store.rs:5581`, `cancellation.rs:379`, `618`, `workflow_failures.rs:236`, `cooperative.rs:1369` |
| X2 | Child start from the parent's completion creates child instances | P, new C | Yes (requested IDs are in the command) | `children.rs:350-500`; `store.rs:5785` |
| X3 | Continue-as-new of a child repoints the instance and writes the parent's link, call and `ChildRunStarted` | C, P | Yes (link) | `continuations.rs:438-571`, `609-659` |
| X4 | **Parent-close policies**: terminate or cancel every open child, recursively up to depth 32 with up to 1,001 children per level | P, every open descendant | **No.** Discovered level by level inside the transaction. | `child_cancellation.rs:23`, `261-350`, `505-547` |
| X5 | **Sibling cancellation**: a failing or winning parallel-group member cancels its open siblings in the same transaction | C, P, each sibling S | **No.** Siblings come from P's history. | `group_cancellation.rs:32-71`; `child_cancellation.rs:190-246`, `558-627`; also through `selection_resume` (`store.rs:6582`, `6591`; `activity_deadlines.rs:726`; `wait_timeouts.rs:365`, `428`) |
| X6 | Cooperative cancellation delivered from a parent to a child it waits on | P, C | Partly (from P's call boundary) | `cooperative.rs:508`; `child_cancellation.rs:120-170` |
| X7 | External signal to another instance | sender, target | Yes (target ID in the command) | `external_signals.rs:93-210` |
| X8 | Schedule trigger: schedule row plus a start; overlap reads the latest instance (cancel and terminate run separately) | schedule, new instance | Yes | `schedule_execution.rs:218-285`, `597-611`, `668-720`; the schedule row is a plain read at `:229` |
| X9 | Carried claims inside a completion of run A lease a task of any run B on the queue; a decline rolls back to a savepoint (InnoDB keeps B's row locks until the end) | A, any B | No | `carried_polls.rs:203-233`, `303-322`; `continuation_v2.rs:318-325`; `store.rs:5666` |
| X10 | Retention deletes link rows naming another, possibly open, instance | pruned run, linked instance | Needs a link read first | `retention.rs:55`; `operator_metrics.rs:1527` |
| X11 | Service and Nexus calls admit against counters for the caller and target namespaces | caller and target boundary | Yes | `service_calls.rs:1472-1600` |

Totals: 7 global, 5 namespace, 6 task-queue, 10 worker, 12 instance or run,
and 11 cross-instance, which is **51 entries**. Three of them hide more than
one invariant:

- **R4** covers both lease fencing and heartbeat fencing.
- **R9** covers wait order, the run summary and the barrier fast path, which
  checks a generation counter.
- **X1** covers the parent write and the all-groups barrier.

Counting those separately gives **54 distinct invariants**.

Fourteen have a database constraint that turns a race into an error rather
than corruption: G5, G6, Q6, W7 (in part), W8, W9, R1, R6 (activities and
timers), R7 (in part), R8, R10, N2 (names), N3 and N4. None of those
constraints turns a race into the *correct answer*. All of the rest rely on
the lock alone.

## Candidate granularities

Every candidate keeps SQLite on `BEGIN IMMEDIATE`. SQLite has one writer, so
it gains only from shorter holds (option B).

### Per namespace

- **Holds automatically:** all N, Q and W invariants and every R and X
  invariant within one namespace.
- **Needs extra mechanisms:**
  - G1-G7 (global rows);
  - R10, because the workflow-ID key space is global;
  - X11 (two namespaces, taken in sorted order);
  - namespace delete must take its own namespace exclusively, which it
    already does under this scheme.
- **Deadlock risk:** small, because a transaction takes at most two namespace
  locks, in sorted order.
- **Gain on the benchmark:** zero, because the race is a single namespace. It
  helps only multi-tenant deployments.
- **Cost:** lowest of all the options.

### Per task queue

Not valid alone. A run's workflow and activity tasks can sit on different
queues, and every R and X invariant is about runs. It is useful only as a
secondary key for Q1, Q4 and Q5.

### Per run

- **Holds automatically:** R1-R6, R9 and R12, once batches are split.
- **Breaks:**
  - R7, R8, R10 and R11, which are per instance;
  - signals, updates, cancellation, signal-with-start and continue-as-new,
    which resolve `current_run_id` and so race a concurrent continue-as-new.
- A per-run scheme needs an instance lock on all of those paths anyway, so it
  becomes "instance plus run" with no extra overlap. It has the same deadlock
  surface as per instance, without the benefit.

### Per workflow instance, all transitions

- **Key:** the workflow ID alone. `workflow_instances.id` is global
  (`store.rs:832-838`), and keying on (namespace, workflow ID) would let two
  namespaces race for one ID (R10).
- **Holds automatically:** R1-R12 and X7 (two keys, sorted).
- **Needs extra mechanisms:**
  - Q2 and Q3: compare-and-set leasing, and a try-lock on the candidate's
    instance;
  - W1-W10: a worker key;
  - N1-N5: namespace keys;
  - G1-G7: a global section;
  - X1-X6 and X9-X10: multi-instance locking (next section).
- **Deadlock risk:** the downward fan-out X4 and X5 locks P and then children,
  while X1 locks C and then P. That is the classic opposite-order pair.
- **Starvation risk:** a hot instance, such as one parent with many
  completing children, serialises on itself. That is the same as today, but
  confined to that instance.

### Hybrid: per instance with a small global section (H, recommended)

This is per instance plus an explicit list of ordered secondary keys, and one
global fence held in **shared** mode by every transition. The fence is
exclusive only for upgrade, trigger repair, and as the escape hatch for
oversized lock sets. The next section describes it.

It differs from #1489 in three ways:

- **Coverage is complete.** Starts, claims, poll binding, timers and
  maintenance are all scoped, so the exclusive section is rare rather than
  half of all transitions.
- **No extra round trips.** The lock set is taken in one statement that
  replaces today's lock statement.
- **No pre-read outside the transaction**, except for immutable links.

### Comparison

| | Namespace | Run | Instance (all) | Hybrid H |
| --- | --- | --- | --- | --- |
| Invariants that hold automatically | 45 of 54, if children stay in their parent's namespace | 11 | 15 | 15 |
| Invariants needing new mechanisms | 9 | 43 | 39 | 39 |
| Two-instance operations | Free | Hard | Hard | Ordered; fan-out is discovered, locked and revalidated |
| Deadlock surface | 2 sorted keys | Large | Large | Ordered classes plus try-lock and bounded retry |
| Benchmark overlap | None | Full | Full | Full |
| Effort | Small | Large | Large | Large, staged |

## The recommended locking design (H)

### Lock classes and order

A transition declares a `TransitionScope` before `begin()` and takes its
locks in this fixed order. Each class is sorted by key and deduplicated.

1. **Global fence, shared.** Exclusive only for G1 operations and escalation.
   - MySQL and MariaDB: the existing marker read with `FOR SHARE` (MySQL) or
     `LOCK IN SHARE MODE` (MariaDB). The upgrade's fence UPDATE still waits
     for every in-flight transition, and later transitions still fail on the
     flipped marker, so G1 is preserved.
   - PostgreSQL: `pg_advisory_xact_lock_shared` on today's key.
2. **Namespace, shared**; exclusive for delete (N1). This class also holds
   the narrow namespace sub-keys: query (N4), search attributes (N2), service
   boundary (N5).
3. **Worker** (W1-W10): shared for claims, completions and lease requests;
   exclusive for registration, deregistration and expiry.
4. **Task queue** (Q1, Q4, Q5): shared for claims and starts; exclusive for
   pause, retirement and patch activation.
5. **Instances**, ascending by workflow ID hash.
6. **Payload buckets**, ascending (they already lock by bucket).
7. Ordinary rows, last.

### Lock mechanism

Use a **striped lock table** on MySQL and MariaDB:

```sql
dw_transition_locks(kind TINYINT, stripe INT, PRIMARY KEY (kind, stripe))
```

It is pre-populated, with for example 65,536 instance stripes. One statement
takes the whole sorted set:

```sql
SELECT stripe FROM dw_transition_locks
WHERE kind=? AND stripe IN (…) ORDER BY kind, stripe FOR UPDATE
```

or `FOR SHARE` for shared keys. InnoDB locks primary-key rows in scan order,
so the order is ascending.

This mechanism has several advantages:

- **Rows always exist.** That covers starts, where `FOR UPDATE` on a missing
  `workflow_instances` row takes a gap lock under REPEATABLE READ, and two
  starts with neighbouring IDs deadlock on insert intention.
- **It is transactional.** Unlike `GET_LOCK`, which is session-scoped and
  survives on a pooled connection.
- **It costs no extra round trips.** It replaces the current lock statement.
- **Hash collisions only over-serialise.** At 65,536 stripes and 6 concurrent
  writers, the collision probability is about 0.02%.

On PostgreSQL, use `pg_advisory_xact_lock(class_key, stripe)`, the two-int
form, which needs no table. Several keys are taken in one `SELECT` with
`ORDER BY`. Advisory locks are transactional and cover rows that do not exist
yet.

**In process**, replace the FIFO mutex with a keyed lock map that uses the
same stripes and order, plus a writer semaphore of `pool_size −
reserved_read_slots`. `transition_slot` becomes N, not 1. The per-key queues
stay FIFO, which preserves G2's fairness within each key.

### Snapshot rules

Take every lock before the first plain read. MySQL's REPEATABLE READ fixes
the read view at the first nonlocking read (#325 note).

Run MySQL write transactions at **READ COMMITTED**, the same as PostgreSQL's
default. Then a row read after a later try-lock is current, and the range
deletes in G7 stop taking next-key locks. Reads that need a stable view stay
on the existing repeatable-read read path. Row-based binlog, the 8.0 default,
is required and is already the harness configuration.

### Two-instance operations

- **Upward writes (X1, X3): child to parent.** P is read from the immutable
  link before `begin()`, then both C and P are locked in sorted order. This
  preserves the all-groups barrier (`children.rs:733-736`): every child close
  takes P's lock.
- **Known peers (X2, X7, X8, X11).** The target IDs are in the request or
  command, so they are sorted into the lock set up front.
- **Downward fan-out (X4, X5, X6, X10) uses discover, lock, revalidate:**
  1. Read the closure without locks: P's open children recursively, or P's
     open group siblings.
  2. Lock P and the closure in sorted order.
  3. Re-read the closure under the locks.

  If the closure is unchanged, proceed. If not, roll back and retry with the
  union. This converges because every change to P's link set (child start,
  child continue-as-new, child retry) writes P and so takes P's lock. Once P
  is locked, P's direct closure is stable.

  The closure is bounded by depth 32 and 1,001 children per level. Above 64
  instances, or after 3 retries, **escalate** to the exclusive global fence.
  That is today's behaviour, so progress is guaranteed and nothing starves.

  This keeps parent-close and sibling cancellation **atomic**, exactly as
  today and as `docs/contracts/child-independent-cancellation.md` requires,
  so no PHP-parity or replay difference arises.

  The alternative is to turn fan-out into durable per-child follow-up tasks.
  That gives simpler locking, but it changes observable atomicity, so it
  should be a separate decision.
- **Carried claims of another run (X9) and ordinary claims (Q2, Q3).** Claims
  use try-locks:
  1. Read candidates without locks.
  2. For each candidate, `try`-lock its instance stripe:
     `FOR UPDATE NOWAIT` on MySQL 8 and MariaDB 10.3+, or
     `pg_try_advisory_xact_lock` on PostgreSQL. This lock is outside the
     sorted order, which is safe because a try-lock never waits.
  3. Re-check the task and the same-run fence, then lease with
     `UPDATE … WHERE id=? AND status=? AND attempt_count=? AND lease_expires_at<=?`
     and require one affected row.
  4. A busy stripe or a lost update moves to the next candidate, which gives
     `SKIP LOCKED` semantics at instance level.
- **Batches (R12).** Timers, cooperative deadlines and timeout cleanup
  already select candidates in a read. They become one transaction per run,
  each with its own lock set.

### Deadlock and starvation

- **Ordered acquisition.** With the class order above, sorted keys within a
  class, try-locks for anything out of order, and escalation for oversized
  sets, no wait-for cycle can form among native transitions.
- **Retry as a safety net.** MySQL 1213, MariaDB 1213 and PostgreSQL `40P01`
  are retried as whole transitions (bounded, with jitter), and a
  `transition_deadlocks_total` counter must stay at zero in qualification.
- **Writer starvation of the exclusive fence.** PostgreSQL queues a new shared
  request behind a waiting exclusive one. InnoDB's behaviour for S requests
  behind a waiting X on the same record must be **verified by a fixture**
  before relying on it for G1. If it does not queue them, the upgrade
  acquires an in-process exclusive gate on every node first. It already holds
  the bootstrap named lock.
- **Hot instance.** A parent with thousands of children completing at once
  serialises on its own stripe. That is the same as today, but local to it.

### Prerequisites that are correct under today's lock

These change no behaviour and can merge with the global lock still on:

- **Compare-and-set** on every lease, status and heartbeat write (R2, R4,
  Q2), with affected rows checked. The fallback history allocator uses
  `x=x+1` (R1).
- **A unique "open workflow task" guard (R3).** Use a generated column
  `open_workflow_guard = CASE WHEN task_type='workflow' AND status IN
  ('ready','leased') THEN workflow_run_id END` with a UNIQUE index, as
  `dw_workflow_turns.open_guard` already does.
- **Upserts:** G5 and G6 become `ON CONFLICT DO NOTHING`. G4 becomes an
  atomic counter column. N4 and N5 become upserts under their own keys.
- **Batches and sweeps:** split the R12 batches into one transaction per run.
  Move the G7 sweeps to maintenance.
- **Request-ID deduplication (R8)** maps the unique violation to the stored
  answer.
- **Workflow-ID reservation (R10)** maps the primary-key violation to
  `workflow_id_reserved_in_namespace` on every start path.

## Statement reduction: the run snapshot (B)

A trace of one negotiated v2 activity continuation found these redundant
statements:

| Read | Sites | Served from |
| --- | --- | --- |
| `SELECT * FROM workflow_runs` (the profile's 5) | `store.rs:6937` (outer `active_run`), `3958` (workflow claim), `6937` via `5331` (nested completion), `3958` (activity claim), `terminal_summary.rs:68` | The first full read |
| `SELECT status FROM workflow_runs` (the profile's 2) | `store.rs:6922`, `2246` | The snapshot, patched by the transaction's own status writes |
| Other run-column reads | `standalone_activities.rs:403`; `store.rs:5253`; `continuation_tail.rs:73` (equal to `history_sequences[run]`); `workflow_turns.rs:1244`; `cooperative.rs:1418` | The snapshot |
| Activation probes (the profile's 3) | `continuation_v2.rs:214`, `store.rs:3658`, `continuation_tail.rs:77` | A "no activation through N" marker set by the first probe. It is dropped by `record_sdk_behavior_flag_activation` (`sdk_behavior_flags.rs:173`), which cannot run on the accept path (`store.rs:4990`). |
| Registration and incarnation | `continuation_v2.rs:184`; `lease_credentials.rs:140`, `169` (twice, via `store.rs:6883` and `6775`); `worker_poll_fence.rs:299` (twice); `local_activities.rs:1053`; conditionally `workflow_turns.rs:588`, `definition_routing.rs:132`, `staged_patch_rollouts.rs:98` | `FENCE_REGISTRATION`'s row, a superset of every one of these |
| **Pool reads while holding the lock** | `admit_activity_carrier` and `admit_workflow_carrier` (`store.rs:5178-5185`) read the registration (`deployments.rs:407`) and `FENCE_ROW` (`worker_poll_fence.rs:269`) on *other* pool connections | Move before `begin()`, or serve from the transaction |
| Rows just written | task row `store.rs:5189`; `SELECT *` after `INSERT activity_executions` `store.rs:5900`; task payload `local_activities.rs:1093`; `ACTIVITY_RESULT_EVENT_SQL`; namespace default `namespaces.rs:139` (already cached per transaction) | Memory |
| Duplicate writes | `status='waiting'` per command (`store.rs:5542`) and again at `5644`; sticky columns at `local_activities.rs:1102` | One combined `UPDATE workflow_runs` after the command loop |
| O(N) history reads | the summary pages the whole history 16 events at a time at commit (`terminal_summary.rs:432-440`); `scope_events` reads the whole history on every completion (`store.rs:5455`, `cancellation_scopes.rs:1177`) | `remembered_events` plus the previous summary's counts. `qualify_v2_statement_counts` excludes these reads (`continuation_v2_tests.rs:73`), so the statement test does not show them. |

That is about 22-27 statements of 117 for a five-step history:

| Statements | Source |
| ---: | --- |
| about 9 | run reads |
| 2 | activation probes |
| about 6 | registration and incarnation reads |
| 2 | pool reads |
| 4-5 | rows just written |
| 1-2 | duplicate writes |
| 3-5 | history pages |

### Snapshot design

Add `run_snapshots: BTreeMap<String, RunSnapshot>` and
`registration_snapshot: Option<…>` to `Transaction`, next to `run_tags` and
`history_sequences` (`transaction.rs:68-106`).

**Seeding.** The first full `workflow_runs` read seeds the run snapshot
(`active_run` or `activity_run`; move it ahead of `closed_run_outcome`). The
first `FENCE_REGISTRATION` row seeds the registration snapshot.

**Invalidation rules:**

1. `last_history_sequence` comes from `history_sequences`, which the
   allocator maintains.
2. **Known writes patch the snapshot in place:** the history counter, status
   to `waiting`, and the sticky columns. On MySQL, MariaDB and PostgreSQL the
   cached row is replaced by a copy holding the written values
   (`Backend::patch_column`, from the vendored drivers' `with_value`), so it
   is still served whole. On SQLite the row is read again (counter and
   status) or dropped (sticky).
3. **Any other write drops the entries it can change.** `Store::query`
   observes every statement, so a forgotten write site cannot serve stale
   data. A write to `workflow_runs` drops run rows, a registration or
   incarnation write drops registrations, and an activation write drops the
   activation probes. A lint test finds writes to these tables that bypass
   it.
4. **Savepoints:**
   - `ContinuationSavepoint` clones both snapshots and
     `rollback_continuation` restores them (`transaction.rs:226-249`).
   - `rollback_poll_claim` clears them, as it clears `run_tags`
     (`transaction.rs:269-279`).
5. **Isolation.** The registration snapshot is valid only while every
   registration writer is serialised against this transaction. Today that is
   the global lock. Under H it is the worker key, shared for this
   transaction and exclusive for registration and deregistration.
   Registration heartbeats that do not take a transition (for example
   `deployments.rs:600`) must be checked. If any of them writes fields the
   fence compares, the fence re-reads instead of using the snapshot.
6. **Debug shadow check.** In debug and test builds, every snapshot hit also
   runs the real read and asserts equality, like the existing debug-only
   reads at `continuation_v2.rs:231` and `390`. The full test suite and the
   parity corpus then prove that the invalidation rules are complete.

The snapshot is per transaction only. Nothing is cached across transactions,
so no cross-node invalidation is needed, and it is correct under the global
lock and under H alike.

## Expected gain

### Model and assumptions

Lock-held time per 30 workflows on the lab host (#1683 general log):

| Transaction | Count | Hold, including commit | Lock time | Share |
| --- | ---: | ---: | ---: | ---: |
| Activity continuation | 150 | 22 ms + 15 ms (2 fsyncs) | 5.55 s | 71% |
| First claim (73 statements) | 30 | about 29 ms | 0.87 s | 11% |
| Start (33 statements) | 30 | about 21 ms | 0.63 s | 8% |
| Poll binding and query cache | about 85 | 2-5 ms + commit | about 0.78 s | 10% (measured) |

That is about 7.8 s per 30 workflows, or about 52 s of the 89 s lab race.

Assumptions:

- Race time scales with total lock-held time. The issue shows the lock
  always queued, with 13.8 ms mean wait.
- An average statement takes about 0.19 ms (22 ms / 117).
- Reads take about 0.15-0.2 ms and writes 0.4-1 ms of server time.
- On the Vultr target, fsync is about 5% of race time (from #1454).
- The 2-vCPU target is close to CPU-saturated during the race: statements
  run 3x slower under load than idle, and #1489 did not speed up.

### Estimates

| Option | Lab host (slow fsync) | `vhp-2c-4gb-amd` (acceptance target) | Why |
| --- | ---: | ---: | --- |
| B: snapshot, redundant reads and duplicate writes | −7 to −10% | −8 to −12% | Removes about 20% of continuation statements, mostly cheap reads: about 15-20% of pre-commit hold, applied to the 71% continuation share. Larger on Vultr because there commit is a smaller part of the hold. |
| B+: also feed summary and scope history from `remembered_events` | a further −2 to −4% | a further −2 to −4% | 3-5 history-page statements per continuation at five steps; grows with history length |
| H: instance locking, full coverage | −15 to −30% | **−5 to +5%** if saturated; up to −25% only with at least 30% CPU idle under load | Overlap recovers fsync wait (40% of lab hold) and lets binlog group commit batch fsyncs. It cannot add CPU, and the lock costs about 0-1 extra statements. |
| H partial (the #1489 shape) | about 0 | **+8.7% measured** | Exclusive drains dominate |
| Per namespace | 0 | 0 | Single-namespace benchmark |
| B + H | −22 to −37% | −5 to −18% if saturated; up to −35% with headroom | Roughly multiplicative |

The acceptance target needs −43% on Vultr (51.25 s to 29.35 s). With the
evidence so far, **no option alone reaches it, and B + H reaches it only if
the target has CPU headroom that has not been measured.** The remaining
lever is MySQL server CPU per write. From the trace:

- 3 history INSERTs, about 6 task writes and about 4 wait writes per
  continuation;
- each of those fires a `dw_child_summary_*` trigger UPDATE;
- the summary upsert;
- inserts that cost 390-960 µs against 35-170 µs on PostgreSQL.

Reducing those is a third option, "fewer and cheaper writes", which deserves
its own issue.

## Rollout

All steps are separately reviewable PRs, and every step except 5 is correct
under the global lock.

0. **Measure first.** The #1502 disposition already asks for this. Run an
   identical-image A/A control on `vhp-2c-4gb-amd`, recording:
   - CPU, steal and iowait for the target, split by mysqld and native;
   - per-kind transition hold and wait histograms. Add
     `transition_hold_seconds` and `transition_wait_seconds` by call site if
     the current metrics cannot give them.

   This decides whether H can pay off on the benchmark. **H needs at least
   about 30% idle CPU under load to be worth building for #1683.**
1. **B behind `DW_TRANSITION_RUN_SNAPSHOT`** (default on after qualification;
   it can be turned off at runtime).
   - Proof: the debug shadow check across the full storage matrix
     (`tests/execution`, every backend), in both shards of the Shared Server
     fixtures database jobs.
   - Also: the replay corpus (`published-go-replay`, the `replay-verification`
     contract), and `qualify_v2_statement_counts` updated to the new counts.
   - Then one Vultr A/B/B/A with the B bundle as a whole.
2. **Prerequisites** ([listed above](#prerequisites-that-are-correct-under-todays-lock)),
   one PR each, with no setting because behaviour is unchanged. The
   generated-column guard and the lock table are additive migrations on all
   four schema families.
3. **Scope declaration and lock audit.** Every `begin()` call site declares a
   `TransitionScope`. A test-only **audit mode** records every run, instance,
   worker, queue and namespace a transaction writes, using the existing hooks
   (`history_sequences`, `summaries`, `run_tags`) plus explicit hooks in the
   few writers outside them. It fails if any was undeclared. Running the
   whole suite and parity corpus in audit mode finds missing cross-instance
   writes deterministically, without needing a race to expose them.
4. **`DW_TRANSITION_LOCKING=global|instance`** (default `global`; SQLite
   ignores it).
   - Instance mode takes the shared fence and the declared lock set.
   - Global mode takes the exclusive fence, so a mixed cluster during a
     rolling change is safe: a global-mode node excludes every instance-mode
     writer.
5. **Qualification of instance mode.** All of these run with two independent
   native processes on one database, on PostgreSQL, MySQL 8.0 and 8.4, and
   MariaDB:
   - **Existing concurrency fixtures:** `same_run_workflow_claims`,
     `update_deadlocks`, `concurrent_waits`,
     `external_payloads/claim_prune_race`, `worker_sessions`,
     `worker_deregistration`, `carried_polls`, `signal_with_start`.
   - **New two-run chaos test.** Seeded random schedules, with fault points
     before commit, of:
     - parent close against child close, under each parent-close policy;
     - sibling fail against sibling fail in `all`, `any` and `settle`
       groups;
     - child continue-as-new against parent close;
     - A signalling B against B signalling A;
     - signal-with-start against start of one ID from two namespaces;
     - registration against completion and heartbeat;
     - pause against claim;
     - namespace delete against start.

     After each run, an **invariant checker** verifies over the database:
     - history sequences gap-free;
     - at most one open workflow task per run;
     - each run closed at most once;
     - every closed child reflected exactly once in its parent;
     - no lease held by a rotated token;
     - pending-query caps respected.

     Every resulting history then goes through cold replay, which refuses
     duplicate commands, as in #1282. `transition_deadlocks_total` must stay
     at zero, with escalations counted and bounded.
   - **Failure:** the kill and restart drills from `small-cluster` and
     `single-region-failover` in instance mode; and the upgrade fence fixture
     (an S-holder versus the marker flip on MySQL and MariaDB).
   - **Performance:** the Vultr A/B/B/A on five-steps and five-local-steps.
     Default flips need the preset gates: wall time improved at least 10%,
     p95 not worse than 5%, drift under 10%.
6. **Default flip per backend** after step 5, keeping `global` available for
   at least one minor release.

**Rollback** is setting `DW_TRANSITION_LOCKING=global` (or
`DW_TRANSITION_RUN_SNAPSHOT=0`) and restarting. The schema additions (lock
table, generated-column guard) are inert under the global lock and can stay.
No data migration is involved, and histories written in either mode are
identical because H preserves the atomicity of every transition.

## Recommendation

**Build B now, and build H, per-workflow-instance locking with a small
shared-mode global section, as the locking change, gated on the step 0
measurement.**

Reasons:

- **B is the most dependable benchmark gain.** It is lock-agnostic, it
  helps SQLite and PostgreSQL too, and it is cheap to make provably safe with
  the shadow check. It removes the redundant work the issue identified.
- **H is the only granularity that overlaps the benchmark's transitions
  while keeping every invariant.**
  - Per namespace gives nothing on a single-namespace race.
  - Per run degenerates to per instance plus more.
  - Per task queue does not protect runs.
- **H's design answers why #1489 lost:**
  - full coverage, so the exclusive section is rare;
  - the lock set taken in the statement that already exists;
  - fan-out kept atomic through discover, lock, revalidate and escalate;
  - claims made safe by compare-and-set and try-locks rather than by the
    fence.
- **Its prerequisites fix latent hazards** that the global lock hides
  (unguarded lease writes, count-then-insert uniqueness, multi-run batches),
  and they land with no behaviour change.

What would change this:

- **Step 0 shows the target CPU-saturated** (under about 15% idle under
  load). Stop H for #1683 after the prerequisites, because it cannot move the
  benchmark. Put the effort into B and "fewer and cheaper writes" instead,
  and keep H for multi-core and slow-disk deployments, where the lab
  numbers say it is worth 15-30%.
- **A multi-tenant deployment needs isolation before throughput.** Per
  namespace is a quarter of H's effort and keeps every two-instance operation
  trivially correct. It is a reasonable first step if #1683's benchmark is
  not the driver.
- **Product decides parent-close and sibling cancellation need not be
  atomic.** Replace discover-lock-revalidate with durable per-child follow-up
  tasks. Locking becomes simpler, at the cost of a visible semantic change
  that needs PHP-parity review.
