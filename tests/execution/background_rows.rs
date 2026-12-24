//! Server #2210: a run that a background pass can't handle doesn't stop the
//! pass for the others, and the Server stays ready.
use super::task_retry::{repair_worker, rows, unsafe_poll};
use super::*;



/// Opens `name` with a turn that leaves `commands`, and returns the run.
async fn open_with(app: &Router, name: &str, commands: Value) -> Value {
    let run = start(app, name).await;
    let turn = unsafe_poll(app, "workflow").await;
    assert_eq!(turn["workflow_id"], name, "{turn}");
    let answer = finish_task(app, &turn, commands).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    run
}

async fn eventually(what: &str, database: &TestDatabase, sql: &'static str) {
    for _ in 0..100 {
        if rows(database, sql).await == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("{what} within ten seconds");
}

#[tokio::test]
async fn a_run_that_a_pass_cannot_handle_does_not_stop_the_others() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    let wait = |seconds: i64| json!([{"type":"start_timer","delay_seconds":seconds}]);
    for kind in ["bad", "good"] {
        open_with(&app, &format!("{kind}-timer"), wait(600)).await;
        open_with(&app, &format!("{kind}-cancelled"), wait(600)).await;
        let asked = request(&app, "POST", &format!("/api/workflows/{kind}-cancelled/cancel"), json!({})).await;
        assert_eq!(asked.0, StatusCode::ACCEPTED, "{}", asked.1);
        // Its cleanup has begun, so that the queue is empty again.
        assert_eq!(unsafe_poll(&app, "workflow").await["workflow_id"], format!("{kind}-cancelled"));
        for late in ["deadline", "lease"] {
            let name = format!("{kind}-{late}");
            open_with(&app, &name, json!([{"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![])),
                "start_to_close_timeout":600,"retry_policy":{"max_attempts":1}}])).await;
            assert_eq!(unsafe_poll(&app, "activity").await["workflow_id"], name);
        }
    }
    // The next event of a broken run collides with one that exists.
    database.execute("UPDATE workflow_runs SET last_history_sequence=last_history_sequence-1 WHERE workflow_instance_id LIKE 'bad-%'").await;
    // On PostgreSQL also a start event that can't be read. Every open run with
    // a time limit has its start event read for its time to clean up.
    if matches!(database, TestDatabase::Postgres { .. }) {
        database.execute("UPDATE workflow_runs SET execution_deadline_at='2037-01-01 00:00:00' WHERE workflow_instance_id='bad-timer'").await;
        database.execute("UPDATE workflow_history_events SET payload='{\"message\":\"a\\u0000b\"}' WHERE event_type='WorkflowStarted' AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='bad-timer')").await;
    }
    for sql in [
        "UPDATE workflow_runs SET cancellation_deadline_at='2020-01-01 00:00:00' WHERE workflow_instance_id LIKE '%-cancelled'",
        "UPDATE activity_executions SET close_deadline_at='2020-01-01 00:00:00' WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id LIKE '%-deadline')",
        "UPDATE workflow_tasks SET lease_expires_at='2020-01-01 00:00:00' WHERE task_type='activity' AND workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id LIKE '%-lease')",
        "UPDATE workflow_run_timers SET fire_at='2020-01-01 00:00:00' WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id LIKE '%-timer')",
    ] {
        database.execute(sql).await;
    }
    eventually("the other run's timer fires", &database, "SELECT COUNT(*) FROM workflow_run_timers t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE r.workflow_instance_id='good-timer' AND t.status='fired'").await;
    eventually("the other cancelled run closes", &database, "SELECT COUNT(*) FROM workflow_runs WHERE workflow_instance_id='good-cancelled' AND status='cancelled'").await;
    eventually("the other activity times out", &database, "SELECT COUNT(*) FROM workflow_history_events e JOIN workflow_runs r ON r.id=e.workflow_run_id WHERE r.workflow_instance_id='good-deadline' AND e.event_type='ActivityTimedOut'").await;
    eventually("the other lost activity fails", &database, "SELECT COUNT(*) FROM workflow_history_events e JOIN workflow_runs r ON r.id=e.workflow_run_id WHERE r.workflow_instance_id='good-lease' AND e.event_type='ActivityFailed'").await;
    // Nothing of a broken run is half done, and the Server says it's ready.
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE workflow_instance_id LIKE 'bad-%' AND status IN ('running','waiting')").await, 4);
    let ready = request(&app, "GET", "/api/ready", Value::Null).await;
    assert_eq!(ready.0, StatusCode::OK, "{}", ready.1);
    // Mended, it goes on by itself.
    database.execute("UPDATE workflow_runs SET last_history_sequence=last_history_sequence+1 WHERE workflow_instance_id='bad-cancelled'").await;
    eventually("the mended run closes", &database, "SELECT COUNT(*) FROM workflow_runs WHERE workflow_instance_id='bad-cancelled' AND status='cancelled'").await;
    runtime.close().await;
    database.remove().await;
}
