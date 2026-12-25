# Workflow tasks

## A run that no worker can replay

The run is blocked, and its `task_attention` says why. The same goes for a run
whose code asks for something that's never valid. The Server tries it again by
itself. What to do and what each field means is in the
[Server reference](server-reference.md#a-run-that-no-worker-can-replay).

## A task that the Server can't hand out

The Server sets the task aside, goes on with the other runs, and tries it again by
itself. The run's `task_attention` says why. More is in the
[Server reference](server-reference.md#a-task-that-the-server-cant-hand-out).

## A task that keeps losing its worker

If a worker takes a workflow task and dies, the task goes to another worker when
its lease ends. If that happens again and again, something is wrong with the task
or the workers. After three losses in a row the Server points it out:

- Run descriptions, observations and lists carry `task_attention` with the reason
  `workflow_task_lease_lost`, the task, the number of losses and the time of the
  last one.
- The list of workflows accepts `task_attention=true` or `false` as a filter if
  cluster info advertises `task_attention_workflow_list`.
- Operator metrics count the runs and tasks concerned.

The mark disappears when the task completes or the run closes.
`DW_V2_WORKFLOW_TASK_LOST_LEASE_ATTENTION_THRESHOLD` changes the number (default
`3`).

## Staged patches

With staged patches, new code for a change ID goes out to the workers first, and
an operator activates it for a task queue later. Runs keep the decision they once
made.

1. Bring every Server to a version that supports it, and
   [upgrade the schema](database.md#upgrade-the-schema).
2. Connect workers that support it.
3. Set `DW_WORKFLOW_TURN_ENROLLMENT=true` on every Server. The default is `false`.

A new run takes part only if at least one live workflow worker serves its queue
and all of them support it. Staging and activating are separate steps, each for
one namespace, task queue and change ID.

Set it back to `false` to stop this for new runs. Runs that take part already keep
their decisions and still need workers that support it.
