//! Server #2210: a run whose task the Server can't hand out never keeps the
//! other runs of its queue from getting theirs. It says so, and is tried again.
use super::task_retry::{completes_run, repair, repair_worker, rows, unsafe_poll};
use super::*;
use chrono::{DateTime, Duration, Utc};

const RUNS: usize = 20;

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    (database, runtime, app)
}

/// What can be wrong with the run `bad`, each by itself.
#[derive(Clone, Copy, Debug)]
enum Broken {
    /// The task's payload has another shape than any Server writes.
    Shape,
    /// The run says that it has more events than there are.
    History,
    /// The database can't read what it stored: PostgreSQL accepts half a
    /// surrogate in JSON and fails on every later read, SQLite accepts any
    /// text. The Server never writes either. MySQL checks JSON when it's
    /// written, so there it is another wrong shape.
    Stored,
}

const EVERY: [Broken; 3] = [Broken::Shape, Broken::History, Broken::Stored];

async fn break_run(database: &TestDatabase, broken: Broken) {
    let sql = match (broken, database) {
        (Broken::Shape, _) => "UPDATE workflow_tasks SET payload='\"text\"' WHERE status='ready' AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')",
        (Broken::History, _) => "UPDATE workflow_runs SET last_history_sequence=last_history_sequence+1 WHERE workflow_instance_id='bad'",
        (Broken::Stored, TestDatabase::Postgres { .. }) => "UPDATE workflow_history_events SET payload='{\"message\":\"a\\ud800b\"}' WHERE sequence=1 AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')",
        (Broken::Stored, TestDatabase::Sqlite(_)) => "UPDATE workflow_history_events SET payload='{\"message\":' WHERE sequence=1 AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')",
        (Broken::Stored, _) => "UPDATE workflow_tasks SET payload='[1]' WHERE status='ready' AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')",
    };
    database.execute(sql).await;
}

/// The close reads the history, too, and nobody can read a text that isn't
/// JSON. The Server never writes one. What it does write, a NUL, is no fault
/// (`local_activity_errors`).
fn closes(database: &TestDatabase, broken: Broken) -> bool {
    !matches!(broken, Broken::Stored) || matches!(database, TestDatabase::MySql { .. })
}

async fn mend(database: &TestDatabase) {
    database.execute("UPDATE workflow_tasks SET payload='{}' WHERE status='ready' AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')").await;
}

async fn describe(app: &Router, workflow: &str) -> Value {
    let (status, described) = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    described
}

fn time(value: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap().with_timezone(&Utc)
}

async fn end_pause(database: &TestDatabase) {
    database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready' AND last_claim_error IS NOT NULL").await;
}

#[tokio::test]
async fn a_run_that_cannot_be_handed_out_does_not_stop_the_others() {
    for broken in EVERY {
        let (database, runtime, app) = setup().await;
        start(&app, "bad").await;
        break_run(&database, broken).await;
        for run in 0..RUNS {
            start(&app, &format!("good-{run}")).await;
        }
        for run in 0..RUNS {
            let turn = unsafe_poll(&app, "workflow").await;
            assert_eq!(turn["workflow_id"], format!("good-{run}"), "{broken:?}: {turn}");
            assert_eq!(finish_task(&app, &turn, completes_run()).await.0, StatusCode::OK);
        }
        assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE status='completed'").await, RUNS as i64, "{broken:?}");
        let shown = describe(&app, "bad").await["task_attention"].clone();
        assert_eq!((&shown["reason"], &shown["task_type"]), (&json!("task_hand_out_failed"), &json!("workflow")), "{broken:?}: {shown}");
        assert!(shown["message"].as_str().unwrap().starts_with("The Server can't hand out the workflow task. "), "{shown}");
        assert!(time(&shown["next_try_at"]) > time(&shown["last_failed_at"]), "{shown}");
        let (status, list) = request(&app, "GET", "/api/workflows?task_attention=true", Value::Null).await;
        assert_eq!((status, &list["workflows"][0]["workflow_id"], &list["workflows"][0]["task_attention"]), (StatusCode::OK, &json!("bad"), &shown), "{list}");
        if closes(&database, broken) {
            let ended = request(&app, "POST", "/api/workflows/bad/terminate", json!({})).await;
            assert_eq!(ended.0, StatusCode::OK, "{broken:?}: {}", ended.1);
        }
        runtime.close().await;
        database.remove().await;
    }
}

// More bad runs than one poll sets aside: the next polls go on behind them.
#[tokio::test]
async fn many_bad_runs_are_passed_in_a_few_polls() {
    let (database, runtime, app) = setup().await;
    for run in 0..45 {
        start(&app, &format!("bad-{run}")).await;
    }
    database.execute("UPDATE workflow_tasks SET payload='\"text\"'").await;
    start(&app, "good").await;
    let mut polls = 0;
    let turn = loop {
        polls += 1;
        let turn = unsafe_poll(&app, "workflow").await;
        if !turn.is_null() { break turn }
        assert!(polls < 6, "the poll doesn't get past the bad runs");
    };
    assert_eq!(turn["workflow_id"], "good");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_pause_grows_and_a_mended_run_goes_on() {
    let (database, runtime, app) = setup().await;
    start(&app, "bad").await;
    break_run(&database, Broken::Shape).await;
    for tries in 0..4 {
        assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
        let shown = describe(&app, "bad").await["task_attention"].clone();
        let pause = time(&shown["next_try_at"]) - time(&shown["last_failed_at"]);
        let longest = Duration::seconds(1 << tries);
        assert!(pause <= longest && pause * 2 > longest / 2, "try {tries}: {pause}");
        assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null, "not before the pause is over");
        assert_eq!(describe(&app, "bad").await["task_attention"], shown);
        // Over, with the same length.
        let sql = match &database {
            TestDatabase::Sqlite(_) => "UPDATE workflow_tasks SET last_claim_failed_at=strftime('%Y-%m-%d %H:%M:%f',last_claim_failed_at,'-1 hour'),available_at=strftime('%Y-%m-%d %H:%M:%f',available_at,'-1 hour')",
            TestDatabase::Postgres { .. } => "UPDATE workflow_tasks SET last_claim_failed_at=last_claim_failed_at-interval '1 hour',available_at=available_at-interval '1 hour'",
            _ => "UPDATE workflow_tasks SET last_claim_failed_at=last_claim_failed_at-interval 1 hour,available_at=available_at-interval 1 hour",
        };
        database.execute(sql).await;
    }
    // A repair tries at once.
    assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
    mend(&database).await;
    assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
    let repaired = repair(&app, "bad").await;
    assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", repaired.1);
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!((&turn["workflow_id"], &turn["workflow_task_attempt"]), (&json!("bad"), &json!(1)), "{turn}");
    assert_eq!(describe(&app, "bad").await["task_attention"], Value::Null);
    assert_eq!(finish_task(&app, &turn, completes_run()).await.0, StatusCode::OK);
    assert_eq!(describe(&app, "bad").await["status"], "completed");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_activity_that_cannot_be_handed_out_does_not_stop_the_others() {
    let (database, runtime, app) = setup().await;
    for run in 0..=RUNS {
        let workflow = if run == 0 { "bad".to_owned() } else { format!("good-{run}") };
        start(&app, &workflow).await;
        let turn = unsafe_poll(&app, "workflow").await;
        let scheduled = finish_task(&app, &turn,
            json!([{"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))}])).await;
        assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    }
    database.execute("UPDATE activity_executions SET retry_policy='\"text\"' WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')").await;
    for run in 1..=RUNS {
        let task = unsafe_poll(&app, "activity").await;
        assert_eq!(task["workflow_id"], format!("good-{run}"), "{task}");
    }
    assert_eq!(unsafe_poll(&app, "activity").await, Value::Null);
    let shown = describe(&app, "bad").await["task_attention"].clone();
    assert_eq!((&shown["reason"], &shown["task_type"]), (&json!("task_hand_out_failed"), &json!("activity")), "{shown}");
    database.execute("UPDATE activity_executions SET retry_policy=NULL WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')").await;
    end_pause(&database).await;
    assert_eq!(unsafe_poll(&app, "activity").await["workflow_id"], "bad");
    assert_eq!(describe(&app, "bad").await["task_attention"], Value::Null);
    runtime.close().await;
    database.remove().await;
}

// The workflow has run, so a cancellation gives it a cleanup. Whether the task
// fails before the request or after it, the run closes with the next poll.
#[tokio::test]
async fn a_cancelled_run_closes_if_its_cleanup_cannot_be_handed_out() {
    for broken in EVERY {
        for failed_before in [true, false] {
            let case = format!("{broken:?}, failed before: {failed_before}");
            let (database, runtime, app) = setup().await;
            if !closes(&database, broken) {
                runtime.close().await;
                database.remove().await;
                continue;
            }
            start(&app, "bad").await;
            let turn = unsafe_poll(&app, "workflow").await;
            assert_eq!(finish_task(&app, &turn, json!([{"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))}])).await.0, StatusCode::OK);
            let activity = unsafe_poll(&app, "activity").await;
            let done = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
                json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],"result":envelope(Payload::Null)})).await;
            assert_eq!(done.0, StatusCode::OK, "{}", done.1);
            break_run(&database, broken).await;
            if failed_before {
                assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null, "{case}");
            }
            let asked = request(&app, "POST", "/api/workflows/bad/cancel", json!({})).await;
            assert_eq!(asked.0, StatusCode::ACCEPTED, "{case}: {}", asked.1);
            assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null, "{case}");
            assert_eq!(describe(&app, "bad").await["status"], "cancelled", "{case}");
            assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status IN ('ready','leased')").await, 0, "{case}");
            runtime.close().await;
            database.remove().await;
        }
    }
}

// A query that can't be handed out ends at its own time limit. The queries of
// other runs don't wait for it, with or without a poll request ID.
#[tokio::test]
async fn a_query_that_cannot_be_handed_out_does_not_stop_the_others() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "queries").await;
    for workflow in ["bad-0", "bad-1", "bad-2", "bad-3", "good"] {
        start(&app, workflow).await;
        let turn = poll(&app, "queries", "workflow").await;
        assert_eq!(finish_task(&app, &turn, completes_run()).await.0, StatusCode::OK);
    }
    let ask = |workflow: String| {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/{workflow}/query/state"), json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await
        })
    };
    for (case, request_id) in [None, Some("once"), None, Some("twice")].into_iter().enumerate() {
        let name = format!("bad-{case}");
        let bad = ask(name.clone());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let events = format!("workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='{name}')");
        // What is stored for the run, and then the entry of the query itself.
        let broken = match &database {
            _ if case > 1 => format!("UPDATE dw_query_cache SET value='{{' WHERE value LIKE '%\"workflow_id\":\"{name}\"%'"),
            TestDatabase::Sqlite(_) => format!("UPDATE workflow_history_events SET payload='{{' WHERE sequence=1 AND {events}"),
            TestDatabase::Postgres { .. } => format!("UPDATE workflow_history_events SET payload='{{\"message\":\"a\\ud800b\"}}' WHERE sequence=1 AND {events}"),
            TestDatabase::MySql { .. } => format!("DELETE FROM workflow_runs WHERE workflow_instance_id='{name}'"),
        };
        database.execute(sqlx::AssertSqlSafe(broken)).await;
        let good = ask("good".into());
        let mut asked = json!({"worker_id":"queries","task_queue":"test","timeout_seconds":5});
        if let Some(id) = request_id {
            asked["poll_request_id"] = json!(id);
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (status, claimed) = request(&app, "POST", "/api/worker/query-tasks/poll", asked).await;
        assert_eq!((status, &claimed["task"]["workflow_id"]), (StatusCode::OK, &json!("good")), "{name}: {claimed}");
        bad.abort();
        good.abort();
    }
    runtime.close().await;
    database.remove().await;
}

// Server #2224: one run whose stored history can't be read must not take down
// health, operator metrics or its task queue page. Each answers 200, counts
// the readable runs and names the damaged run; the damaged run's own pages
// refuse with workflow_history_unreadable rather than storage_unavailable.
#[tokio::test]
async fn operator_pages_still_answer_when_one_run_history_is_unreadable() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let damage = match &database {
        TestDatabase::Postgres { .. } => {
            "UPDATE workflow_history_events SET payload='{\"message\":\"a\\ud800b\"}' WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')"
        }
        TestDatabase::Sqlite(_) => {
            "UPDATE workflow_history_events SET payload='{\"message\":' WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad')"
        }
        TestDatabase::MySql { .. } => {
            // MySQL and MariaDB reject invalid JSON when written.
            runtime.close().await;
            database.remove().await;
            return;
        }
    };
    let bad_run_id = start(&app, "bad").await["run_id"].as_str().unwrap().to_owned();
    for run in 0..3 {
        start(&app, &format!("good-{run}")).await;
    }
    repair_worker(&app).await;
    database.execute(damage).await;

    let expected_skipped = json!([{"workflow_id": "bad", "run_id": bad_run_id, "reason": "workflow_history_unreadable"}]);

    // Before polling: bad is still due and ready on queue "test", exercising
    // definition_for_queue as well as command_contract_metrics.
    let (status, metrics) = request(&app, "GET", "/api/system/operator-metrics", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{metrics}");
    let contracts = &metrics["operator_metrics"]["command_contracts"];
    assert_eq!(
        (&metrics["operator_metrics"]["runs"]["total"], &contracts["actionable_backfill_needed_runs"], &contracts["unreadable_runs"], &contracts["skipped_runs"]),
        (&json!(4), &json!(3), &json!(1), &expected_skipped),
        "{metrics}"
    );

    let (status, health) = request(&app, "GET", "/api/system/health", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    let check = health["health"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "command_contract_snapshots")
        .unwrap();
    assert_eq!(
        (&check["status"], &check["data"]["unreadable_runs"], &check["data"]["skipped_runs"]),
        (&json!("warning"), &json!(1), &expected_skipped),
        "{health}"
    );

    let (status, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{queue}");
    assert_eq!(queue["definition_routing"]["runs"].as_array().unwrap().len(), 3, "{queue}");
    assert_eq!(
        (&queue["definition_routing"]["unreadable_runs"], &queue["definition_routing"]["skipped_runs"], &queue["repair"]["needs_attention"]),
        (&json!(1), &expected_skipped, &json!(true)),
        "{queue}"
    );

    // Polling sets bad aside and runs every good workflow to completion; the
    // three operator pages still answer 200 afterwards.
    for run in 0..3 {
        let turn = unsafe_poll(&app, "workflow").await;
        assert_eq!(turn["workflow_id"], format!("good-{run}"), "{turn}");
        assert_eq!(finish_task(&app, &turn, completes_run()).await.0, StatusCode::OK);
    }
    for path in ["/api/system/health", "/api/system/operator-metrics", "/api/task-queues/test"] {
        let (status, body) = request(&app, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }

    // Single-run pages of the damaged run refuse with workflow_history_unreadable
    // instead of 503 storage_unavailable.
    for path in [
        "/api/workflows/bad".to_owned(),
        format!("/api/workflows/bad/runs/{bad_run_id}/history"),
        "/api/workflows/bad/debug".to_owned(),
    ] {
        let (status, body) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(
            (status, &body["reason"]),
            (StatusCode::INTERNAL_SERVER_ERROR, &json!("workflow_history_unreadable")),
            "{path}: {body}"
        );
    }

    runtime.close().await;
    database.remove().await;
}
