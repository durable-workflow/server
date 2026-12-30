//! Server #2012: the steps a redrive copies with their whole record, and the
//! ones it still refuses.
use super::redrive::{FINGERPRINT, complete_activity, fail_activity, fail_workflow_at, redrive_report, start_echo};
use super::*;

const CAPABILITIES: [&str; 4] = ["local_activities", "memo_upserts", "workflow_updates", "typed_search_attributes"];

async fn worker(app: &Router, runtime: &str) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test",
        "runtime":runtime,"supported_workflow_types":["echo","child"],"supported_activity_types":["a","b"],"capabilities":CAPABILITIES,
        "workflow_definition_fingerprints":{"echo":FINGERPRINT,"child":FINGERPRINT},"workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":[]}],
            "updates":[],"update_validators":[],"update_contracts":[]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn count(database: &TestDatabase, sql: String) -> i64 {
    task_retry::rows(database, Box::leak(sql.into_boxed_str())).await
}

fn text(value: &str) -> Value {
    envelope(Payload::String(value.into()))
}

fn activity(kind: &str) -> Value {
    json!({"type":"schedule_activity","retry_policy":{"max_attempts":1},"activity_type":kind,"arguments":envelope(Payload::Array(vec![]))})
}

fn member(base: i64, index: i64, kind: &str) -> Value {
    let frame = json!({"parallel_group_id":format!("parallel-activities:{base}:2"),"parallel_group_kind":"activity",
        "parallel_group_base_sequence":base,"parallel_group_size":2,"parallel_group_index":index});
    let mut command = activity(kind);
    for (field, value) in frame.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([frame]);
    command
}

fn local() -> Value {
    json!({"type":"record_local_activity","activity_type":"local.echo","arguments":envelope(Payload::Array(vec![])),
        "result":text("local"),"outcome":"completed","attempts":[{"attempt_id":"w-1","attempt_number":1,"outcome":"completed","duration_ms":5}]})
}

/// Answers the next workflow task of `run` with `commands`.
async fn answer(app: &Router, run: &Value, commands: Value) -> Value {
    let task = poll(app, "worker", "workflow").await;
    assert_eq!(&task["run_id"], run, "{task}");
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let (status, body) = request_protocol(app, "POST", &path, completion(&task, commands), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    task
}

/// Runs activity `b`, fails it, and fails the run at `step`.
async fn fail_at(app: &Router, step: i64) {
    let failing = poll(app, "worker", "activity").await;
    assert_eq!(failing["activity_type"], "b", "{failing}");
    fail_activity(app, &failing).await;
    fail_workflow_at(app, step, &failing).await;
}

fn steps(history: &Value) -> Vec<(String, Value)> {
    history.as_array().unwrap().iter().map(|event| (event["event_type"].as_str().unwrap().to_owned(), event["payload"]["sequence"].clone()))
        .filter(|(kind, _)| !matches!(kind.as_str(), "StartAccepted" | "WorkflowStarted")).collect()
}

async fn report(app: &Router, workflow: &str, run: &Value) -> (Value, Value) {
    redrive_report(&request(app, "GET", &format!("/api/workflows/{workflow}/runs/{}", run.as_str().unwrap()), Value::Null).await.1)
}

/// Describe and redrive both refuse with `reason`, and the run stays current.
async fn refused(app: &Router, workflow: &str, run: &Value, reason: &str) {
    assert_eq!(report(app, workflow, run).await, (json!(false), json!(reason)), "{workflow}");
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/runs/{}/redrive", run.as_str().unwrap()), json!({})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!(reason)), "{body}");
    let (_, current) = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await;
    assert_eq!(&current["run_id"], run, "{current}");
}

async fn redriven(app: &Router, workflow: &str, run: &Value, step: i64) -> Value {
    assert_eq!(report(app, workflow, run).await, (json!(true), Value::Null), "{workflow}");
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/runs/{}/redrive", run.as_str().unwrap()), json!({})).await;
    assert_eq!((status, &body["resume_step_sequence"]), (StatusCode::ACCEPTED, &json!(step)), "{body}");
    body["run_id"].clone()
}

// A run that took a signal, called a child, caught an activity failure, ran a
// local activity, upserted a memo and finished a parallel group is redriven
// with all of it copied. Nothing completed is offered to a worker again, and
// a redrive of the redrive copies the same steps.
#[tokio::test]
async fn redrive_copies_every_completed_step_without_running_it_again() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "python").await;
    let source = start_echo(&app, "rr-all", json!({})).await["run_id"].clone();
    answer(&app, &source, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    let (status, body) = request(&app, "POST", "/api/workflows/rr-all/signal/finish", json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    answer(&app, &source, json!([{"type":"start_child_workflow","workflow_type":"child","arguments":envelope(Payload::Array(vec![]))}])).await;
    let child = poll(&app, "worker", "workflow").await;
    assert_eq!(child["workflow_type"], "child", "{child}");
    let done = finish_task(&app, &child, json!([{"type":"complete_workflow","result":text("from the child")}])).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    answer(&app, &source, json!([activity("a")])).await;
    let caught = poll(&app, "worker", "activity").await;
    fail_activity(&app, &caught).await;
    let entries = envelope(Payload::Map(std::collections::BTreeMap::from([("note".into(), Payload::String("by code".into()))])));
    answer(&app, &source, json!([local(), {"type":"upsert_memo","entries":entries}, member(6, 0, "a"), member(6, 1, "a")])).await;
    for _ in 0..2 {
        complete_activity(&app, &poll(&app, "worker", "activity").await).await;
    }
    let mut last = poll(&app, "worker", "workflow").await;
    if last["task_id"].is_null() {
        last = poll_with_timeout(&app, "worker", "workflow", 5).await;
    }
    let scheduled = finish_task(&app, &last, json!([activity("b")])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    fail_at(&app, 8).await;
    let original = run_history(&app, &json!("rr-all"), &source).await;
    let of = |history: &Value, kind: &str, sequence: i64| history.as_array().unwrap().iter()
        .find(|event| event["event_type"] == kind && event["payload"]["sequence"] == sequence).unwrap_or_else(|| panic!("{kind} {sequence}: {history}"))["payload"].clone();
    let received = |history: &Value| history.as_array().unwrap().iter().find(|event| event["event_type"] == "SignalReceived").unwrap()["payload"].clone();

    let mut from = source.clone();
    for again in [true, false] {
        let run = redriven(&app, "rr-all", &from, 8).await;
        let history = run_history(&app, &json!("rr-all"), &run).await;
        let expected = [("SignalWaitOpened", json!(1)), ("SignalReceived", Value::Null), ("SignalApplied", json!(1)),
            ("ChildWorkflowScheduled", json!(2)), ("ChildRunStarted", json!(2)), ("ChildRunCompleted", json!(2)),
            ("ActivityScheduled", json!(3)), ("ActivityStarted", json!(3)), ("ActivityFailed", json!(3)),
            ("ActivityScheduled", json!(4)), ("ActivityStarted", json!(4)), ("ActivityCompleted", json!(4)),
            ("MemoUpserted", json!(5)), ("ActivityCompleted", json!(6)), ("ActivityCompleted", json!(7))];
        assert_eq!(steps(&history), expected.map(|(kind, sequence)| (kind.to_owned(), sequence)), "{history}");
        for event in history.as_array().unwrap().iter().skip(2) {
            assert_eq!(event["payload"]["reused_from_run_id"], from, "{event}");
            assert!(event["payload"]["reused_recorded_at"].is_string(), "{event}");
        }
        // The same signal and the same child run, with activity executions of
        // this run's own.
        assert_eq!(received(&history)["signal_id"], received(&original)["signal_id"]);
        assert_eq!(of(&history, "ChildRunCompleted", 2)["child_workflow_run_id"], child["run_id"]);
        for (kind, sequence) in [("ActivityFailed", 3), ("ActivityCompleted", 4)] {
            let (copy, first) = (of(&history, kind, sequence), of(&original, kind, sequence));
            assert_ne!(copy["activity_execution_id"], first["activity_execution_id"], "{copy}");
            assert_eq!(copy["activity_execution_id"], of(&history, "ActivityScheduled", sequence)["activity_execution_id"], "{copy}");
        }
        assert_eq!(of(&history, "ActivityFailed", 3)["exception"], of(&original, "ActivityFailed", 3)["exception"]);
        for sequence in [6, 7] {
            assert_eq!(of(&history, "ActivityCompleted", sequence)["parallel_group_path"],
                of(&original, "ActivityCompleted", sequence)["parallel_group_path"], "{history}");
        }
        assert_eq!(count(&database, format!("SELECT COUNT(*) FROM workflow_runs WHERE message_cursor_position=1 AND id='{}'", run.as_str().unwrap())).await, 1);
        let failures = format!("SELECT COUNT(*) FROM workflow_run_summaries WHERE exception_count=1 AND id='{}'", run.as_str().unwrap());
        assert_eq!(count(&database, failures).await, 1, "the copied failure counts in the new run too");
        assert!(poll(&app, "worker", "activity").await["task_id"].is_null(), "no completed activity runs again");

        let task = answer(&app, &run, json!([activity("b")])).await;
        assert_eq!(task["history_events"].as_array().unwrap().len(), history.as_array().unwrap().len(), "{task}");
        if again {
            fail_at(&app, 8).await;
            from = run;
            continue;
        }
        complete_activity(&app, &poll(&app, "worker", "activity").await).await;
        answer(&app, &run, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        let (_, described) = request(&app, "GET", "/api/workflows/rr-all", Value::Null).await;
        assert_eq!((&described["status"], &described["memo"]["note"]), (&json!("completed"), &json!("by code")), "{described}");
        let children = count(&database, "SELECT COUNT(*) FROM workflow_runs WHERE workflow_type='child'".into()).await;
        assert_eq!(children, 1, "the child ran once");
        from = run;
    }
    // The run's bundle passes the exporter's own checks with the copies in it.
    let path = format!("/api/workflows/rr-all/runs/{}/history/export", from.as_str().unwrap());
    let (status, bundle) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    runtime.close().await;
    database.remove().await;
}

// An activity whose timeout failed the run is a failed step like any other.
#[tokio::test]
async fn redrive_resumes_at_an_activity_that_timed_out() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "python").await;
    let source = start_echo(&app, "rr-timeout", json!({})).await["run_id"].clone();
    answer(&app, &source, json!([activity("a")])).await;
    complete_activity(&app, &poll(&app, "worker", "activity").await).await;
    let mut slow = activity("b");
    slow["start_to_close_timeout"] = json!(10);
    answer(&app, &source, json!([slow])).await;
    let late = poll(&app, "worker", "activity").await;
    database.execute("UPDATE activity_executions SET close_deadline_at='2020-01-02 03:04:05.123456' WHERE activity_type='b'").await;
    let mut history = Value::Null;
    for _ in 0..100 {
        history = run_history(&app, &json!("rr-timeout"), &source).await;
        if steps(&history).iter().any(|(kind, _)| kind == "ActivityTimedOut") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(steps(&history).iter().any(|(kind, _)| kind == "ActivityTimedOut"), "{history}");
    fail_workflow_at(&app, 2, &late).await;
    let run = redriven(&app, "rr-timeout", &source, 2).await;
    let history = run_history(&app, &json!("rr-timeout"), &run).await;
    assert_eq!(steps(&history), [("ActivityCompleted".to_owned(), json!(1))], "{history}");
    runtime.close().await;
    database.remove().await;
}

// The Go SDK replays neither a copied local activity nor a copied group, and
// no SDK replays a group with its failed member missing.
#[tokio::test]
async fn redrive_refuses_records_the_worker_cannot_replay() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "go").await;
    let source = start_echo(&app, "rr-local", json!({})).await["run_id"].clone();
    answer(&app, &source, json!([local(), activity("b")])).await;
    fail_at(&app, 2).await;
    refused(&app, "rr-local", &source, "unsupported_local_activity").await;

    let source = start_echo(&app, "rr-group", json!({})).await["run_id"].clone();
    answer(&app, &source, json!([member(1, 0, "a"), member(1, 1, "a")])).await;
    for _ in 0..2 {
        complete_activity(&app, &poll(&app, "worker", "activity").await).await;
    }
    answer(&app, &source, json!([activity("b")])).await;
    fail_at(&app, 3).await;
    refused(&app, "rr-group", &source, "unsupported_parallel_group").await;
    // A worker of an SDK that replays both takes the place of the Go worker.
    database.execute("UPDATE workflow_worker_registrations SET runtime='rust'").await;
    for workflow in ["rr-local", "rr-group"] {
        let (_, current) = request(&app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await;
        assert_eq!(report(&app, workflow, &current["run_id"]).await, (json!(true), Value::Null), "{workflow}");
    }

    let source = start_echo(&app, "rr-partial", json!({})).await["run_id"].clone();
    answer(&app, &source, json!([member(1, 0, "a"), member(1, 1, "b")])).await;
    complete_activity(&app, &poll(&app, "worker", "activity").await).await;
    fail_at(&app, 2).await;
    refused(&app, "rr-partial", &source, "unsupported_parallel_group").await;
    runtime.close().await;
    database.remove().await;
}
