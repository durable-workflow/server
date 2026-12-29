//! Server #2075: guard debug-build future sizes and deepest completion stack
//! usage so regressions fail clearly instead of overflowing 2 MiB test threads.
use super::{
    Runtime,
    backend::Backend,
    carried_polls,
    external_resolution::PreparedCommands,
    history_pages::HistoryPages,
    memo_limits::StructuralLimits,
    scope_checkpoint::Checkpoint,
    store::Store,
    transaction::Transaction,
};
use serde_json::{Value, json};
use sqlx::{MySql, Postgres, Sqlite};
use std::{collections::BTreeMap, future::Future, sync::Arc};
use tokio::sync::Semaphore;

/// Boxed public entry points must only hold a pointer-sized future handle so
/// callers never accumulate 200+ KiB frames on a 2 MiB debug test thread stack.
const MAX_BOXED_OUTER_BYTES: usize = 64;

/// Even the inner unboxed state machine of each hot path must stay well below
/// the previous 176-430 KiB debug frames so building it before boxing stays
/// comfortably inside the 1.5 MiB stack budget.
const MAX_INNER_FRAME_BYTES: usize = 32 * 1024;

/// Top-level `Runtime` dispatch futures must also stay small so Axum route
/// handlers never stack multiple large backend frames.
const MAX_RUNTIME_FUTURE_BYTES: usize = 24 * 1024;

fn size_of_future<A, F: Future>(_: impl FnOnce(A) -> F) -> usize {
    std::mem::size_of::<F>()
}

/// Compile-time/zero-DB check of future sizes across SQLite, PostgreSQL, and
/// MySQL so stack growth fails with a clear byte budget report before it can
/// crash a 2 MiB debug test thread.
#[test]
fn debug_future_sizes_stay_within_stack_budget() {
    fn assert_sizes<DB: Backend>()
    where
        for<'c> &'c mut DB::Connection: sqlx::Executor<'c, Database = DB>,
        DB::Arguments: sqlx::IntoArguments<DB>,
        for<'q> &'q str: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
        for<'q> Option<&'q str>: sqlx::Encode<'q, DB>,
        for<'q> Option<DB::EncodedDocument>: sqlx::Encode<'q, DB>,
        for<'q> String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
        for<'q> i64: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
        for<'r> i64: sqlx::Decode<'r, DB>,
        usize: sqlx::ColumnIndex<DB::Row>,
    {
        type CheckpointArgs<DB> = (
            &'static Store<DB>,
            Transaction<'static, DB>,
            <DB as sqlx::Database>::Row,
            &'static Value,
            &'static Checkpoint,
            &'static PreparedCommands,
            &'static BTreeMap<usize, super::local_activities::Record>,
            &'static BTreeMap<usize, String>,
        );
        let name = DB::NAME;
        let (outer_query_poll, inner_query_poll) =
            super::queries::coordinated_query_poll_future_sizes::<DB>();
        let checks = [
            (
                "complete_or_checkpoint_in (boxed)",
                size_of_future(|store: &'static Store<DB>| {
                    store.complete_or_checkpoint_in(
                        "",
                        Value::Null,
                        Arc::new(Semaphore::new(1)),
                        PreparedCommands::default(),
                        None,
                        carried_polls::Config {
                            pages: HistoryPages::default(),
                            default_wait: 0,
                            protocol: None,
                        },
                        StructuralLimits::default(),
                        None,
                        None,
                        None,
                        false,
                        None,
                    )
                }),
                MAX_BOXED_OUTER_BYTES,
            ),
            (
                "complete_or_checkpoint_in_inner",
                size_of_future(|store: &'static Store<DB>| {
                    store.complete_or_checkpoint_in_inner(
                        "",
                        Value::Null,
                        Arc::new(Semaphore::new(1)),
                        PreparedCommands::default(),
                        None,
                        carried_polls::Config {
                            pages: HistoryPages::default(),
                            default_wait: 0,
                            protocol: None,
                        },
                        StructuralLimits::default(),
                        None,
                        None,
                        None,
                        false,
                        None,
                    )
                }),
                MAX_INNER_FRAME_BYTES,
            ),
            (
                "poll_with_trace_registration (boxed)",
                size_of_future(|store: &'static Store<DB>| {
                    store.poll_with_trace_registration(
                        Value::Null,
                        "workflow",
                        "1.20",
                        HistoryPages::default(),
                        0,
                        Default::default(),
                    )
                }),
                MAX_BOXED_OUTER_BYTES,
            ),
            (
                "poll_with_trace_registration_inner",
                size_of_future(|store: &'static Store<DB>| {
                    store.poll_with_trace_registration_inner(
                        Value::Null,
                        "workflow",
                        "1.20",
                        HistoryPages::default(),
                        0,
                        Default::default(),
                    )
                }),
                MAX_INNER_FRAME_BYTES,
            ),
            (
                "checkpoint_prefix (boxed)",
                size_of_future(|(store, tx, row, body, cp, ext, local, exc): CheckpointArgs<DB>| {
                    store.checkpoint_prefix(
                        tx,
                        row,
                        body,
                        &[],
                        cp,
                        ext,
                        local,
                        exc,
                        StructuralLimits::default(),
                    )
                }),
                MAX_BOXED_OUTER_BYTES,
            ),
            (
                "checkpoint_prefix_inner",
                size_of_future(|(store, tx, row, body, cp, ext, local, exc): CheckpointArgs<DB>| {
                    store.checkpoint_prefix_inner(
                        tx,
                        row,
                        body,
                        &[],
                        cp,
                        ext,
                        local,
                        exc,
                        StructuralLimits::default(),
                    )
                }),
                MAX_INNER_FRAME_BYTES,
            ),
            ("coordinated_query_poll (boxed)", outer_query_poll, MAX_BOXED_OUTER_BYTES),
            ("coordinated_query_poll_inner", inner_query_poll, MAX_INNER_FRAME_BYTES),
            (
                "deliver_cancellation (boxed)",
                size_of_future(|store: &'static Store<DB>| {
                    store.deliver_cancellation("", Value::Null, Arc::new(Semaphore::new(1)))
                }),
                MAX_BOXED_OUTER_BYTES,
            ),
            (
                "deliver_cancellation_inner",
                size_of_future(|store: &'static Store<DB>| {
                    store.deliver_cancellation_inner("", Value::Null, Arc::new(Semaphore::new(1)))
                }),
                MAX_INNER_FRAME_BYTES,
            ),
        ];
        for (label, bytes, limit) in checks {
            println!("stack_budget backend={name} fn={label} bytes={bytes} limit={limit}");
            assert!(
                bytes <= limit,
                "{name} {label} future is {bytes} bytes, exceeding debug stack budget of {limit} bytes"
            );
        }
    }

    assert_sizes::<Sqlite>();
    assert_sizes::<Postgres>();
    assert_sizes::<MySql>();

    for (label, bytes) in [
        (
            "Runtime::complete_workflow",
            size_of_future(|r: &'static Runtime| {
                r.complete_workflow("", Value::Null, None, Some("1.20"))
            }),
        ),
        (
            "Runtime::poll_with_trace_registration",
            size_of_future(|r: &'static Runtime| {
                r.poll_with_trace_registration(
                    Value::Null,
                    "workflow",
                    "1.20",
                    HistoryPages::default(),
                    0,
                    Default::default(),
                )
            }),
        ),
        (
            "Runtime::deliver_cancellation",
            size_of_future(|r: &'static Runtime| r.deliver_cancellation("", Value::Null)),
        ),
    ] {
        println!("stack_budget fn={label} bytes={bytes} limit={MAX_RUNTIME_FUTURE_BYTES}");
        assert!(
            bytes <= MAX_RUNTIME_FUTURE_BYTES,
            "{label} future is {bytes} bytes, exceeding budget {MAX_RUNTIME_FUTURE_BYTES}"
        );
    }
}

/// Runs the workflow poll -> complete (with continuation tail) cycle on a
/// thread capped at 1.5 MiB (Server #2075's target ceiling).
#[test]
fn workflow_completion_path_runs_inside_1_5_mib_stack() {
    let handle = std::thread::Builder::new()
        .name("stack-budget-1.5mib".into())
        .stack_size(1536 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let temp = tempfile::tempdir().unwrap();
                let runtime = Runtime::open(
                    temp.path().join("stack.sqlite").to_str().unwrap(),
                    "test-token".into(),
                )
                .await
                .unwrap();
                let reg = runtime
                    .register(json!({
                        "worker_id": "stack-worker",
                        "task_queue": "stack-q",
                        "runtime": "rust",
                        "sdk_version": "6.17.0",
                        "build_id": "build-1",
                        "supported_workflow_types": ["stack-wf"],
                        "supported_activity_types": ["stack-act"],
                        "capabilities": ["sticky_execution", "sticky_history_suffix"],
                        "capability_manifest": {
                            "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
                            "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
                            "sticky_execution": {"supported": true, "minimum_protocol_version": "1.18"},
                            "sticky_history_suffix": {"supported": true, "minimum_protocol_version": "1.18", "version": 1}
                        }
                    }))
                    .await
                    .unwrap();
                let reg_token = reg["registration_token"].clone();
                let started = runtime
                    .start(
                        json!({
                            "workflow_id": "stack-budget-wf",
                            "workflow_type": "stack-wf",
                            "task_queue": "stack-q",
                            "input": {"codec": "avro", "blob": "wwHioz3/VYAiNwA="}
                        }),
                        None,
                    )
                    .await
                    .unwrap();
                let wf_poll = runtime
                    .poll_with_trace_registration(
                        json!({
                            "worker_id": "stack-worker",
                            "registration_token": reg_token,
                            "task_queue": "stack-q",
                            "timeout_seconds": 0,
                            "supported_workflow_types": ["stack-wf"]
                        }),
                        "workflow",
                        "1.20",
                        HistoryPages::default(),
                        0,
                        Default::default(),
                    )
                    .await
                    .unwrap();
                let task = &wf_poll["task"];
                let task_id = task["task_id"].as_str().unwrap().to_owned();
                let completed = runtime
                    .complete_workflow(
                        &task_id,
                        json!({
                            "lease_owner": "stack-worker",
                            "registration_token": reg_token,
                            "workflow_task_attempt": task["workflow_task_attempt"],
                            "sticky_cache": {
                                "worker_id": "stack-worker",
                                "workflow_id": "stack-budget-wf",
                                "run_id": started["run_id"],
                                "build_id": "build-1",
                                "ttl_seconds": 300,
                                "history_last_sequence": task["history_events"].as_array().and_then(|e| e.last()).and_then(|e| e["sequence"].as_i64()).unwrap_or(1)
                            },
                            "activity_poll": {
                                "worker_id": "stack-worker",
                                "task_queue": "stack-q",
                                "poll_request_id": "stack-poll-1",
                                "timeout_seconds": 0
                            },
                            "continuation_tail": {"version": 2},
                            "commands": [
                                {
                                    "type": "schedule_activity",
                                    "activity_type": "stack-act",
                                    "arguments": {"codec": "avro", "blob": "wwHioz3/VYAiNwA="}
                                }
                            ]
                        }),
                        None,
                        Some("1.20"),
                    )
                    .await
                    .unwrap();
                assert_eq!(completed["run_id"], started["run_id"]);
                assert_eq!(completed["recorded"], true);
                assert_eq!(completed["continuation_tail"]["version"], 2);
                assert_eq!(completed["activity_poll"]["leased"], true);
                runtime.close().await;
            });
        })
        .unwrap();
    handle.join().unwrap();
}
