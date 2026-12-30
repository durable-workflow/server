# Worker command declarations

Workers can advertise `workflow_command_contracts`, keyed by workflow type,
during registration. Each entry describes that workflow's queries, signals and
updates, including any handler parameter contracts and update validators.

An explicitly supplied empty entry declares that the workflow has no commands.
The Server retains it when admitting a workflow from the selected worker cohort.
Bounded run observations then report an empty contract with
`source=durable_history` and `backfill_needed=false`.

Omitting a workflow's entry leaves its contract unavailable. A missing or null
top-level map on a first registration produces no declarations. When a worker
reregisters, omitting the map retains its applicable declarations. Sending null
or an empty map clears them. Null entries, malformed command lists and unnamed
handler contracts return HTTP 422 during registration. Command and handler names
must be nonblank and no longer than 255 characters.

Send parameter metadata as a list of objects in argument order. The Server keeps
the first parameter with each nonblank name and discards unnamed entries. A
missing or non-list parameter value produces an empty list. A parameter position
is an integer. Without one, it is the parameter's position among the retained
entries.

**The declaration of the worker that completed the run's last workflow task
counts.** A run starts with the declaration of a worker on its queue that matches
its namespace, workflow type and build cohort, and `WorkflowStarted` keeps that one.
From the first completed task on, the worker's own declaration replaces it as a
whole:

- If a signal was missing in the first worker's declaration, the run takes it as
  soon as a worker that declares it has completed a task of the run.
- If the new worker declares fewer signals, queries or updates, the run refuses the
  others from then on, such as with `404 unknown_signal`.
- A worker that declares nothing for the type changes nothing.
- A run that started before any worker had registered takes every signal and passes
  on every query, also later on. Only the arguments of a declared name are checked.
  Its updates wait for the first completed task (`409 contract_pending`), and then
  an undeclared one is unknown.
- A task that is claimed and not completed changes nothing.

**An encrypted signal to a workflow that declares the signal's parameters needs a
running worker.** The Server can't read the arguments, so it asks a worker to check
them before it accepts the signal. Without one it answers `409
protected_signal_validation_unavailable`. Send the signal again when a worker is
back.

The refusal's message and `command_contract` in the run's details show the
declaration that counts. It isn't part of the history.
