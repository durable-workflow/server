# Interleaving explorer

The interleaving explorer (`tests/interleavings.rs`) drives an in-process
Native Server through many orderings of worker steps, external events and
clock moves. After every step, and again once the run is quiet, it checks
protocol invariants. It reproduces Server #1946, #1947, #1968 and #1969 from
scratch, without a new SDK to stumble on them (durable-workflow/.github#823,
item 3).

## How an execution runs

Each execution opens a fresh Server: a copied, already migrated SQLite file,
or a new PostgreSQL, MySQL or MariaDB database when
`DW_EXECUTION_POSTGRES_URL` or `DW_EXECUTION_MYSQL_URL` is set. Every exchange passes through the
published-spec checker from `tests/execution/published_schemas.rs`. Time moves
only through the debug simulation clock (`runtime::simulation`) followed by
`Runtime::simulation_maintenance_tick()`. The explorer's worker heartbeats
whenever the clock moves, as a live worker does every ten seconds.

A scenario (`tests/interleavings/scenarios.rs`) names:

- a workflow type and its activity types;
- one or more command-contract declarations for the worker's registration;
- external events: start, signal, update, query, cancel and terminate;
- a script that decides each workflow turn from the task's history;
- each activity's rules: failures, timeout, whether the worker may register
  again while it holds the activity, and whether it heartbeats for cancellation.

The explorer interleaves these steps:

| Step | What it does |
| --- | --- |
| `register[<shape>]` | registers the worker with one declaration |
| `<event>` | sends one external event, such as `signal:stop=now` |
| `poll-workflow`, `turn-step` | leases a workflow task; sends the script's next call or completion |
| `expire-lease` | moves the clock past the held lease |
| `poll-activity`, `complete-activity`, `fail-activity` | the activity worker's steps |
| `heartbeat`, `acknowledge-cancellation`, `activity-timeout` | |
| `register-again` | the worker holding the activity registers its ID again, as after an outage, and reports the activity with its new token |
| `overlapping-worker` | another process registers the ID, and the one holding the activity goes on with its first token |
| `restart-worker` | the worker holding the activity dies and its ID registers again: nobody reports the activity |
| `block-replay`, `repair` | the worker reports that it can't replay the turn; an operator repairs the run during the pause |
| `advance-clock` | moves the clock to the next timer, scheduled retry or end of a blocked task's pause |

After its explicit steps, every execution drains. It sends the events not yet
sent. The worker then takes every task it can without moving the clock. Then
the clock moves to the next timer, deadline or retry, and the cycle repeats
until the run closes or nothing changes.

## Invariants

| Invariant | Holds when |
| --- | --- |
| `liveness` | a waiting run always has a workflow task, activity, child, timer or scheduled retry that can wake it |
| `signal-delivered` | an accepted signal that the bound contract declares has a task to deliver it, once the worker has drained |
| `arrivals` | a task's history applies every message that arrived before it was handed out, in the order in which they arrived; see [which stay for a later one](contracts/workflow-messages.md) |
| `message-once` | a signal or an update is applied once, and each update gets one answer, its own |
| `update-closes` | every accepted update completes or fails; once the workflow has seen the run's cancellation, it closes with the run and needs no task |
| `cleanup-runs` | a cancelled run whose worker takes every task never runs into the end of its cleanup time |
| `shield-holds`, `refused-delivery-is-free` | a worker may confirm a reserved activity in a shield at any time, and a refused reservation is back in the queue |
| `starts-when-confirmed`, `unconfirmed-is-free` | a worker that can confirm gets every activity as a reservation, and one that it gives back or doesn't confirm in time is free, and it can't start it any more |
| `answered-is-released` | once the workflow has answered its cancellation, no activity that it left open is still out of its queue |
| `cancelled-step-stays-unstarted` | an activity that the run's cancellation ends doesn't start after the request |
| `admission` | an open, bound run accepts a signal or update that its contract declares |
| `history-sequence`, `history-append-only` | history has no gaps and is never rewritten |
| `one-terminal-event` | there is exactly one terminal event, and it comes last (see below for the only events allowed after it) |
| `status-matches-history`, `expected-outcome` | the run's status agrees with its terminal event and with what the script decided |
| `resume-context` | a leased task carries every resume field, and the source it names is something that woke it. A task that applies messages names none |
| `own-end-counts` | a run is cancelled only if its workflow was given the cancellation. Otherwise it ends as the workflow did and says that the cancellation came too late (Server #2233) |
| `query-answers`, `query-clock` | a query returns what the worker answered, and the query task's `server_time` is the Server's simulated clock (Server #1989) |
| `idempotent-retry` | repeating a request with the same identity returns the same outcome and adds no history. An accepted signal or update returns the same command. A refused signal's repeat is refused the same way with a new command, because only an accepted command reserves its key (Server #934) |
| `turn-accepted` | the Server accepts a turn the script built from the task's own history |
| `attempts-within-policy` | no activity attempt is delivered beyond what its retry policy allows (Server #2033) |
| `attempt-survives-registration` | registering again adds no history, and the old and new tokens can both renew the held attempt exactly when it could be renewed before (Server #2033) |
| `replay-blocks`, `blocked-run-shows`, `repair-tries-now` | after a worker couldn't replay a turn, the same task is offered again by itself; the run says that it's blocked for as long; a repair offers the task at once and changes nothing else (Server #2109) |
| `published-spec` | every request and response validates against the published specs |
| `server-error` | there is no 5xx response and no failed maintenance tick |

Some answers look like breaches but are documented behaviour. The invariants
allow these, and nothing else:

- **Events after the terminal event.** Closing a run resolves its accepted
  updates in the same transaction. It records a failed `UpdateCompleted` that
  names the terminal reason, then `MessageCursorAdvanced`
  (`tests/execution/terminal_updates.rs`). An update sent to a closed run
  records `UpdateRejected` (`tests/execution/rejected_updates.rs`).
- **Repeating an activity result.** A repeated activity result gets the
  stale-attempt receipt: 409 with `recorded: false` and
  `reason: stale_attempt` (`tests/execution/activity_result_repeats.rs`).
- **Repeating an update.** A repeated update returns the same `update_id` and
  `command_id`. Its status moves with the update: 202 while it is accepted,
  200 once it has completed, 422 once it has failed.
- **Repeating terminate.** This request carries no idempotency key.
  A repeat finds the run closed and gets 409 `rejected_not_active`, with no
  new history.
- **Refusals marked `retryable: true`.** A refusal such as `contract_pending`
  records nothing. The explorer sends the request again, as a caller would,
  and expects no receipt for the refusal.
- **Queries.** A query waits behind a leased workflow task, and a ready
  workflow task holds it until a worker takes that turn
  (`src/runtime/queries.rs`). The explorer's worker finishes those turns
  before it takes the query, including after the clock has moved. A query
  sent during a turn reaches the Server before that turn ends: the step waits
  for it. Finishing the turn first is a step of its own.
- **A task per wake.** An activity's outcome records a workflow task even
  when one is already ready. Only parallel groups coalesce
  (`src/runtime/selections.rs`). A task that stayed ready while another
  turn ran may therefore name a wake that turn already consumed. The
  resume-context check accepts that wake, provided the history records it.
- **The first task tried again.** A run's first task names no source. When a
  worker couldn't replay it, a later task can take its turn before the first is
  offered again, and then its history holds events that woke other tasks. The
  check accepts that, provided the task named no source before either. Every
  task that is leased again must name the source it named the last time.

## Exploration

- **Breadth-first search.** The search runs over step prefixes, with
  stateless re-execution and state hashing. The fingerprint covers the event
  types in history, the run status, the pending tasks, the worker's held
  task and activity, and which events have been sent. Each new state is
  drained once. A state already seen is pruned, together with everything
  under it.
- **Openings.** A scenario can name the steps to the state it is about, when
  the search would reach that state late or never. The search then starts from
  there as well as from nothing. Orderings that change the opening itself are
  left to the other start and to the walks.
- **Replayed prefixes.** Before its last step, each ordering must be in the
  state that its earlier steps reached when they were first explored.
  Otherwise the run fails with `explorer-repeat`, because the search would no
  longer explore what it reports. The failure names what differs.
- **Seeded random walks.** Walks use SplitMix64, so the same seed gives the
  same walk. Each walk ends with a drain.
- **Shrinking.** For each broken invariant, the explorer deletes chunks of
  steps and then single steps. It replays each candidate, skipping steps that
  are no longer enabled, and keeps the shortest one that breaks the same
  invariant.

Each finding prints the scenario, the invariant, the search depth or walk
seed, the shrunk steps, the ordering it was first found as, a replay command,
the run's liveness and pending tasks, the tail of its history and the last
exchanges:

```
DW_EXPLORER_REPLAY='scope-cancel:register[s],start,poll-workflow,turn-step,turn-step,poll-activity' \
  cargo test --test interleavings replay -- --nocapture
```

`replay` prints every exchange of that ordering.

With `DW_EXPLORER_REPEAT=200`, the same command runs the steps 200 times and
fails if they reach different states. It prints what differs. Use it for a
`explorer-repeat` finding: either the Server decides something by chance, or
the steps depend on how long they take.

A clock step that would end within five seconds of another deadline goes on
until two seconds after it, for that reason. The order in which the step ends
before that deadline is then missing, so the coverage counts such steps. Give
the scenario deadlines that lie further apart, so that both orders are explored.

With two clocks, each step first goes to the time at which the deadline has
passed for the one Server and not for the other. The next step goes past both.

The simulated clock goes on by at most 20 milliseconds during one exchange, so
a machine that stalls ends no pause and no lease. A finding names its slowest
exchange in real time.

## What a run covered

At the end, each scenario reports what was really explored:

```
coverage planted on sqlite: 112 orderings reached a new state, 24 a known one, 0 walks, 0 diverged; every reachable state seen
  advance-clock: took effect in 92 orderings, 73 of them with at least two steps after it; did nothing 0 times
```

- **Did nothing** counts steps that found nothing to do. A poll can be empty
  for a good reason, for example when the ready task is one that waits. A clock
  step that does nothing is a sign that something is wrong.
- **At least two steps after it** shows whether a step was tried early in an
  ordering and not only at its end.
- **Orderings left when the budget ended** tells that the scenario has more
  states than the budget allowed.

A long run also prints its progress every minute. The nightly run puts the
coverage on the page of each job.

The search is tested too: a scenario with a planted bug that needs two clock
steps in a row, with more steps after them, must be found by the breadth-first
search. A test also checks that the nightly jobs together run every scenario.

## Tiers and settings

- **Fast tier.** `cargo test --test interleavings` runs every scenario at its
  fast budget, on SQLite, each in a process of its own and as many side by side as
  there are CPUs. It is part of `cargo test --all-targets` in the `native-tests` job.
- **Deep tier.** `DW_EXPLORER_TIER=deep` raises every budget. The
  `Interleaving explorer (deep)` workflow runs it nightly, and on dispatch, on
  SQLite, PostgreSQL, MySQL and MariaDB, with a seed that changes each run. Each
  execution on a networked backend creates and migrates its own database.
  That takes about 0.85 s on PostgreSQL and about 10 s on MySQL, against
  0.19 s on SQLite. For that reason PostgreSQL explores 25% of the SQLite
  budget, and MySQL and MariaDB 5% each. The MariaDB job and two of the SQLite
  jobs explore two Servers, whose clocks are three seconds apart. Lines about MariaDB in a job's log say
  `mysql`, because both use the same driver. The scenarios are split over parallel jobs so that each
  stays well below the time limit of five hours.

| Setting | Effect |
| --- | --- |
| `DW_EXPLORER_SCENARIO` | runs the named scenarios, separated by commas |
| `DW_EXPLORER_SHARD` | of those, runs only the ones named here; the nightly jobs split the scenarios with it |
| `DW_EXPLORER_SEED` | changes the walk seeds |
| `DW_EXPLORER_STATES`, `DW_EXPLORER_WALKS` | set one budget for every scenario |
| `DW_EXPLORER_SCALE` | scales every budget, as a percentage |
| `DW_EXPLORER_CLOCKS` | explores two Servers on one database: `3000` gives the one that hands out tasks a clock 3 seconds ahead of the one that gets everything else |
| `DW_EXPLORER_SKIP` | turns invariants off by name, to look past a known finding |
| `DW_EXPLORER_KEEP` | keeps each SQLite database and prints where it is |

## Validation against the bugs it was built for

Each bug was reintroduced on a scratch branch of `main` (798aaf0b0) by
reverting its fix. Each run used the fast tier on SQLite with the default
seed. The search found each bug at the fast budget, and so did random walks
alone (`DW_EXPLORER_STATES=0`, 40 walks).

#2063 was found by hand and checked later, on the branch that fixes it. Its
ordering needs two clock steps. Until then the breadth-first search moved the
clock only when the step was one of the last two, so it didn't reach orderings
of that kind.

| Bug | Fix reverted | Scenario | Breadth-first search | Random walk | Invariant | Shrunk reproduction (then drain) |
| --- | --- | --- | --- | --- | --- | --- |
| #1946 | #1950 | `scope-cancel` | depth 6 (state 23) | seed `0x9f82b982d064548e`, 12 steps | `liveness` | `register[s],start,poll-workflow,turn-step,turn-step,poll-activity` |
| #1947 | #1951 (keeping the #1969 fix) | `signal-handler` | depth 1 (state 11) | seed `0x6c66b0986467bcf3`, 3 steps | `signal-delivered` | `start` |
| #1968 | #1976 | `signal-handler`, `activity-signal` | depth 0 (state 1) | seed `0x6c66b0986467bcf3`, 3 steps | `resume-context` | the first leased task, with no explicit steps |
| #1969 | #1976, with `DW_EXPLORER_SKIP=resume-context` | `signal-handler` | depth 1 (state 3) | seed `0x6c66b0986467bcf3`, 3 steps | `signal-delivered` | `register[s+u]` (search), `register[s+q]` (walk) |
| #2063 | the group fix of #2063 | `group-update` | depth 8 (state 33) | not tried alone | `liveness` | `register[u],start,update:bump=2,poll-workflow,turn-step,turn-step,advance-clock,advance-clock` |
| #2063, a held update's task stayed open | the follow-up fix of #2063 | `cancel-child-update` | its opening (state 1) | not tried alone | `liveness` | `start,register[u],poll-workflow,turn-step,cancel,poll-workflow,turn-step` |

## Adding a scenario

Add a `Scenario` to `SCENARIOS` with a script that reads only the task's
history and the answers to its own calls in this turn. A finding that turns
out to be documented behaviour belongs in the list above, with the test that
documents it, and the invariant then allows it. Any other finding is a
Server issue.
