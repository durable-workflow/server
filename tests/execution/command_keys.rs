//! Server #934: a caller's request_id makes a signal or update retry safe. A
//! retry with the same command intent gets the original receipt, before any
//! run gate and with nothing written; the same key with a different intent
//! is a typed conflict, also with nothing written.
use super::*;

fn input(value: i64, key: Option<&str>) -> Value {
    let mut body = json!({"input":envelope(Payload::Array(vec![Payload::Long(value)]))});
    if let Some(key) = key {
        body["request_id"] = json!(key);
    }
    body
}

async fn signal(app: &Router, workflow: &str, name: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/signal/{name}"), body).await
}

async fn received(app: &Router, started: &Value) -> usize {
    run_history(app, &started["workflow_id"], &started["run_id"]).await.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived").count()
}

#[tokio::test]
async fn sqlite_signal_acknowledges_one_committed_event_under_writer_contention() {
    use std::time::Duration;
    use tokio::time::timeout;

    let database = TestDatabase::Sqlite(tempfile::tempdir().unwrap());
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "unrelated-receipt-poller").await;
    let (status, run) = request(
        &app,
        "POST",
        "/api/workflows",
        json!({
            "workflow_id": "signal-ack", "workflow_type": "echo", "task_queue": "signal-ack",
            "input": envelope(Payload::Array(vec![])),
        }),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");

    let polling_app = app.clone();
    let mut held_poll = tokio::spawn(async move {
        request(&polling_app, "POST", "/api/worker/workflow-tasks/poll", json!({
            "worker_id": "unrelated-receipt-poller", "task_queue": "test", "timeout_seconds": 15,
        })).await
    });
    assert!(timeout(Duration::from_millis(50), &mut held_poll).await.is_err());

    let writer = super::read_snapshots::hold_transition_lock(&database).await;
    let request_body = input(1, Some("signal-ack-under-contention"));
    let acknowledgement = signal(&app, "signal-ack", "finish", request_body.clone());
    tokio::pin!(acknowledgement);
    assert!(timeout(Duration::from_millis(75), &mut acknowledgement).await.is_err());
    assert_eq!(received(&app, &run).await, 0);
    writer.release().await;

    let (status, original) = timeout(Duration::from_secs(5), &mut acknowledgement)
        .await
        .expect("a signal answers when the writer releases SQLite");
    assert_eq!(status, StatusCode::ACCEPTED, "{original}");
    assert_eq!(original["retained"], false);
    assert_eq!(received(&app, &run).await, 1);

    let (status, retry) = signal(&app, "signal-ack", "finish", request_body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
    assert_eq!(retry["command_id"], original["command_id"], "{retry}");
    assert_eq!(retry["run_id"], original["run_id"], "{retry}");
    assert_eq!(retry["retained"], true);
    assert_eq!(received(&app, &run).await, 1);

    assert!(!held_poll.is_finished(), "the unrelated poll is still waiting");
    held_poll.abort();
    assert!(held_poll.await.unwrap_err().is_cancelled());
    runtime.close().await;
    database.remove().await;
}

fn assert_conflict(response: &(StatusCode, Value), retained: &Value, part: &str) {
    assert_eq!(response.0, StatusCode::CONFLICT, "{}", response.1);
    assert_eq!((response.1["reason"].clone(), response.1["outcome"].clone()),
        (json!("request_id_conflict"), json!("rejected_request_id_conflict")), "{}", response.1);
    assert_eq!(response.1["retained_command_id"], retained["command_id"], "{}", response.1);
    assert_eq!(response.1["conflict"], json!([part]), "{}", response.1);
}

#[tokio::test]
async fn signal_retries_return_the_original_receipt_and_conflicts_write_nothing() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "keyed-worker").await;
    let started = start(&app, "keyed-signals").await;

    let original = signal(&app, "keyed-signals", "finish", input(1, Some("lost-response"))).await;
    assert_eq!(original.0, StatusCode::ACCEPTED, "{}", original.1);
    let retry = signal(&app, "keyed-signals", "finish", input(1, Some("lost-response"))).await;
    assert_eq!(retry.0, StatusCode::ACCEPTED, "{}", retry.1);
    for field in ["command_id", "run_id", "command_sequence", "outcome", "signal_name"] {
        assert_eq!(retry.1[field], original.1[field], "{field}: {}", retry.1);
    }
    assert_eq!((retry.1["retained"].clone(), retry.1["intent_verified"].clone()), (json!(true), json!(true)), "{}", retry.1);
    assert_eq!(received(&app, &started).await, 1);

    // The same key with other arguments or another name is refused unwritten.
    let before = table_counts(&database).await;
    assert_conflict(&signal(&app, "keyed-signals", "finish", input(2, Some("lost-response"))).await, &original.1, "arguments");
    assert_conflict(&signal(&app, "keyed-signals", "other", input(1, Some("lost-response"))).await, &original.1, "name");
    assert_eq!(table_counts(&database).await, before, "a conflict writes nothing");

    // Without a key every signal is its own command, as before.
    for _ in 0..2 {
        assert_eq!(signal(&app, "keyed-signals", "finish", input(1, None)).await.0, StatusCode::ACCEPTED);
    }
    assert_eq!(received(&app, &started).await, 3);

    // A key at the 255-character request_id limit fits: it is stored as a
    // fixed-width token, not in the 191-character column as given.
    let long = "k".repeat(255);
    let first = signal(&app, "keyed-signals", "finish", input(1, Some(&long))).await;
    assert_eq!(first.0, StatusCode::ACCEPTED, "{}", first.1);
    assert_eq!(signal(&app, "keyed-signals", "finish", input(1, Some(&long))).await.1["command_id"], first.1["command_id"]);

    // Concurrent retries admit one signal and share its receipt.
    let racing: Vec<_> = (0..4).map(|_| signal(&app, "keyed-signals", "finish", input(5, Some("racing")))).collect();
    let answers = futures_util::future::join_all(racing).await;
    for answer in &answers {
        assert_eq!(answer.0, StatusCode::ACCEPTED, "{}", answer.1);
        assert_eq!(answer.1["command_id"], answers[0].1["command_id"], "{}", answer.1);
    }
    assert_eq!(received(&app, &started).await, 5);

    // After the run closes, the retry still gets the original receipt instead
    // of a closed-run refusal, and nothing is recorded.
    // Buffered signals reopen the run's task until each has been seen.
    for _ in 0..10 {
        let task = poll(&app, "keyed-worker", "workflow").await;
        if task.is_null() {
            break;
        }
        let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(history.as_array().unwrap().iter().any(|event| event["event_type"] == "WorkflowCompleted"), "{history}");
    let before = table_counts(&database).await;
    let closed = signal(&app, "keyed-signals", "finish", input(1, Some("lost-response"))).await;
    assert_eq!((closed.0, closed.1["command_id"].clone()), (StatusCode::ACCEPTED, original.1["command_id"].clone()), "{}", closed.1);
    assert_eq!(table_counts(&database).await, before);
    let fresh = signal(&app, "keyed-signals", "finish", input(1, Some("after-close"))).await;
    assert_eq!((fresh.0, fresh.1["reason"].clone()), (StatusCode::CONFLICT, json!("run_not_active")), "{}", fresh.1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn keyed_receipts_survive_continue_as_new() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "keyed-worker").await;
    let started = start(&app, "keyed-continued").await;
    let original = signal(&app, "keyed-continued", "finish", input(1, Some("before-continue"))).await;
    assert_eq!(original.0, StatusCode::ACCEPTED, "{}", original.1);
    let task = poll(&app, "keyed-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"continue_as_new"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let retry = signal(&app, "keyed-continued", "finish", input(1, Some("before-continue"))).await;
    assert_eq!(retry.0, StatusCode::ACCEPTED, "{}", retry.1);
    assert_eq!((retry.1["command_id"].clone(), retry.1["run_id"].clone()),
        (original.1["command_id"].clone(), started["run_id"].clone()), "{}", retry.1);
    assert_conflict(&signal(&app, "keyed-continued", "finish", input(3, Some("before-continue"))).await, &original.1, "arguments");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn update_retries_with_different_arguments_are_conflicts() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "keyed-update-worker").await;
    start(&app, "keyed-update").await;
    open_update_wait(&app, "keyed-update-worker").await;
    let path = "/api/workflows/keyed-update/update/set";
    let body = |value: i64, key: &str| {
        let mut body = input(value, Some(key));
        body["wait_for"] = json!("accepted");
        body
    };
    let original = request(&app, "POST", path, body(1, "update-key")).await;
    assert_eq!(original.0, StatusCode::ACCEPTED, "{}", original.1);
    let retry = request(&app, "POST", path, body(1, "update-key")).await;
    assert_eq!((retry.1["update_id"].clone(), retry.1["command_id"].clone()),
        (original.1["update_id"].clone(), original.1["command_id"].clone()), "{}", retry.1);
    // Before #934 this retry silently got the original receipt.
    let before = table_counts(&database).await;
    assert_conflict(&request(&app, "POST", path, body(2, "update-key")).await, &original.1, "arguments");
    assert_eq!(table_counts(&database).await, before, "a conflict writes nothing");
    // A key longer than the 191-character column, as a token, is admitted.
    let long = "u".repeat(200);
    let admitted = request(&app, "POST", path, body(4, &long)).await;
    assert_eq!(admitted.0, StatusCode::ACCEPTED, "{}", admitted.1);
    assert_eq!(request(&app, "POST", path, body(4, &long)).await.1["update_id"], admitted.1["update_id"]);
    runtime.close().await;
    database.remove().await;
}

/// Retention removes a pruned run's request-key digests with its commands, so
/// an argument digest never outlives the command it guards. Another run's
/// digest stays, and the pruned report keeps PHP's keys.
#[tokio::test]
async fn retention_prunes_request_key_digests_with_their_commands() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let pruned = start(&app, "pruned-keys").await;
    start(&app, "kept-keys").await;
    for workflow in ["pruned-keys", "kept-keys"] {
        let sent = signal(&app, workflow, "finish", input(1, Some("retained-key"))).await;
        assert_eq!(sent.0, StatusCode::ACCEPTED, "{}", sent.1);
    }
    const INTENTS: &str = "SELECT COUNT(*) FROM dw_command_intents";
    assert_eq!(task_retry::rows(&database, INTENTS).await, 2);

    let (status, body) = request(&app, "POST", "/api/workflows/pruned-keys/terminate", json!({"reason":"close"})).await;
    assert!(status.is_success(), "{body}");
    let (status, report) = request(&app, "POST", "/api/system/retention/pass",
        json!({"run_ids":[pruned["run_id"]]})).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["pruned"], 1, "{report}");
    assert!(!report.to_string().contains("intent"), "the report keeps PHP's keys: {report}");
    assert_eq!(task_retry::rows(&database, INTENTS).await, 1, "only the pruned run's digest is gone");
    const KEPT: &str = "SELECT COUNT(*) FROM dw_command_intents i JOIN workflow_commands c ON c.id=i.command_id WHERE c.workflow_instance_id='kept-keys'";
    assert_eq!(task_retry::rows(&database, KEPT).await, 1, "the other run keeps its digest");
}

#[tokio::test]
async fn unicode_request_keys_use_the_character_limit_and_keep_retry_identity() {
    for (kind, action) in [("signal", "signal/finish"), ("update", "update/set")] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        update_worker(&app, "unicode-key-worker").await;
        let started = start(&app, "unicode-keys").await;
        if kind == "update" {
            open_update_wait(&app, "unicode-key-worker").await;
        }
        let path = format!("/api/workflows/unicode-keys/{action}");
        for character in ["é", "🦀"] {
            let key = character.repeat(255);
            assert_eq!(key.chars().count(), 255);
            assert!(key.len() > 255);
            let original = request(&app, "POST", &path, input(1, Some(&key))).await;
            assert_eq!(original.0, StatusCode::ACCEPTED, "{kind}: {}", original.1);
            assert_eq!(original.1["request_id"], key);
            assert_eq!((original.1["retained"].clone(), original.1["intent_verified"].clone()),
                (json!(false), json!(true)), "{}", original.1);
            let before = table_counts(&database).await;
            let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let replies = futures_util::future::join_all((0..4).map(|_| {
                request(&app, "POST", &path, input(1, Some(&key)))
            })).await;
            for (status, reply) in replies {
                assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
                assert_eq!(reply["command_id"], original.1["command_id"]);
                assert_eq!(reply["run_id"], original.1["run_id"]);
                assert_eq!(reply["request_id"], key);
                assert_eq!((reply["retained"].clone(), reply["intent_verified"].clone()),
                    (json!(true), json!(true)), "{reply}");
                if kind == "update" {
                    assert_eq!(reply["update_id"], original.1["update_id"]);
                }
            }
            assert_conflict(&request(&app, "POST", &path, input(2, Some(&key))).await,
                &original.1, "arguments");
            let too_long = character.repeat(256);
            let refused = request_refused(&app, "POST", &path, input(1, Some(&too_long)), "request id too long").await;
            assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
            assert_eq!(refused.1["reason"], "validation_failed", "{}", refused.1);
            assert_eq!(table_counts(&database).await, before);
            assert_eq!(run_history(&app, &started["workflow_id"], &started["run_id"]).await, history);
        }
        runtime.close().await;
        database.remove().await;
    }
}

/// A rejected update holds its key: the same input gets the first answer
/// again, and other input is refused instead of getting that answer.
#[tokio::test]
async fn a_rejected_update_keeps_its_key_and_compares_the_input() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "rejected-worker").await;
    start(&app, "rejected-update").await;
    open_update_wait(&app, "rejected-worker").await;
    let path = "/api/workflows/rejected-update/update/missing";
    let original = request(&app, "POST", path, input(1, Some("rejected-key"))).await;
    assert!(original.0.is_client_error(), "{}", original.1);
    assert_eq!(original.1["update_status"], "rejected", "{}", original.1);
    let before = table_counts(&database).await;
    let retry = request(&app, "POST", path, input(1, Some("rejected-key"))).await;
    assert_eq!((retry.0, &retry.1["update_id"]), (original.0, &original.1["update_id"]), "{}", retry.1);
    assert_eq!((retry.1["retained"].clone(), retry.1["intent_verified"].clone()), (json!(true), json!(true)), "{}", retry.1);
    assert_conflict(&request(&app, "POST", path, input(2, Some("rejected-key"))).await, &original.1, "arguments");
    assert_eq!(table_counts(&database).await, before, "a retry writes nothing");
    runtime.close().await;
    database.remove().await;
}
