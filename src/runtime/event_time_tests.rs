//! A workflow goes on with the time at which its task was handed out. If a
//! Server with a faster clock handed it out, the next events aren't older.
use super::Storage;
use super::super::{completion_cost_tests::{commands, complete, runtime}, cooperative::timestamp, store::{Store, now}};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};

#[tokio::test]
async fn no_event_is_older_than_the_task_that_writes_it() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = runtime(&directory).await;
    let Storage::Sqlite(store) = runtime.storage.as_ref() else { unreachable!() };
    let mut fast = Store::new(store.pool.clone());
    let ahead = now() + TimeDelta::seconds(2);
    fast.test_claim_at = Some(ahead);
    let task = fast.poll(json!({"worker_id": "w", "task_queue": "test", "timeout_seconds": 0}), "workflow", "1.20").await.unwrap()["task"].clone();
    // Right behind the handout itself.
    assert_eq!(task["started_at"], timestamp(ahead + TimeDelta::milliseconds(1)));
    let mut all = commands("condition that is true", 1);
    all.extend(commands("timer", 1));
    complete(&runtime, &task, all).await;
    let events: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT event_type,payload,recorded_at FROM workflow_history_events ORDER BY sequence").fetch_all(&store.pool).await.unwrap();
    let satisfied = events.iter().position(|(kind, ..)| kind == "ConditionWaitSatisfied").unwrap();
    let payload: Value = serde_json::from_str(&events[satisfied].1).unwrap();
    assert_eq!(payload["resolved_at"], task["started_at"]);
    assert_eq!(events.last().unwrap().0, "TimerScheduled");
    for (kind, _, at) in &events[satisfied..] {
        assert!(timestamp(*at) >= timestamp(ahead), "{kind} is older than its task: {at}");
    }
    runtime.close().await;
}
