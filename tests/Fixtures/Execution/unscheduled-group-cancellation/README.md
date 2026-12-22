# Cancellation at a group that was never scheduled

Each run was cancelled before its first workflow task. The worker then
delivered the cancellation at the parallel group the workflow starts with, and
ran its cleanup. `recorded_histories_keep_their_cleanup_sequences` in
`tests/execution/unscheduled_group_cancellation.rs` sends the same steps to the
Server and expects the same sequences.

| File | Recorded with | Group | First cleanup step |
| --- | --- | --- | --- |
| `go-native-3.57.0.json` | Go SDK on Native 3.57.0. A copy of `native-3.57.0-group-cancellation-before-group-export.json` from the Go SDK | 2 activities | 2 |
| `php-timers.json` | PHP SDK 3.63.1 | 3 timers | 4 |
| `python-timers.json` | Python SDK 2.56.1 | 3 timers | 4 |
| `rust-timers.json` | Rust SDK 6.9.0 | 3 timers | 4 |

The PHP, Python and Rust files hold the `history_events` of the run's history
export, recorded with the Server change for issue 2050.
