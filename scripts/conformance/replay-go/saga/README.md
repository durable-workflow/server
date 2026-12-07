# Go saga restart

Run the published Go v0.13.0 and v0.14.0 workers against the pinned Native
3.38.3 image on an x86-64 Linux host with Docker. Use an empty result directory.

```sh
python3 scripts/conformance/replay-go/saga_restart.py --result-dir /tmp/go-saga-restart
```

The writer records a child failure and compensation, then stops while the
parent waits for a signal. The other published worker resumes the same run.
The runner checks the original history prefix, the durable turn boundaries,
and a single application of compensation and of the resume signal. It runs
the offline reader against the original completed export without networking.

Both directions retain checkpoint and terminal histories and a receipt.
The runner reports failure when either offline reader rejects the export.
