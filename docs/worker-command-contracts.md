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
accepts numeric values and numeric strings. When missing or nonnumeric, it
defaults to the parameter's position among the retained entries.

The declaration must match the run's namespace, task queue, workflow type and
selected build cohort. A later registration applies to new admissions and
preserves the original run's durable snapshot. Existing runs with missing
metadata remain unavailable until an explicit supported recovery can establish
their original contract.
