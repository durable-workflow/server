//! Server #2106: an activity without a policy is retried without a limit,
//! with growing waits, and history doesn't grow with the attempts.
use super::*;

const LONG_AGO: &str = "'2020-01-02 03:04:05.000000'";
const WAITS: [i64; 8] = [1, 2, 4, 8, 16, 32, 64, 100];

async fn count(database: &TestDatabase, sql: String) -> i64 {
    task_retry::rows(database, Box::leak(sql.into_boxed_str())).await
}

fn act(extra: Value) -> Value {
    let mut command = json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![Payload::Long(7)]))});
    command.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    command
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| &event["payload"]).collect()
}

struct Case {
    database: TestDatabase,
    app: Router,
    started: Value,
}

impl Case {
    /// A run whose first workflow task issued `commands`.
    async fn with(workflow: &str, commands: Value) -> Case {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register(&app, "worker", json!(["echo"]), json!(["act", "other", "undo"])).await;
        let started = start(&app, workflow).await;
        let task = poll(&app, "worker", "workflow").await;
        let (status, body) = finish_task(&app, &task, commands).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        Case { database, app, started }
    }

    async fn history(&self) -> Value {
        run_history(&self.app, &self.started["workflow_id"], &self.started["run_id"]).await
    }

    /// Makes every waiting retry due.
    async fn due(&self) {
        self.database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET available_at={LONG_AGO} WHERE task_type='activity' AND status='ready'"))).await;
    }

    async fn claim(&self) -> Value {
        self.due().await;
        let task = poll(&self.app, "worker", "activity").await;
        assert!(task["task_id"].is_string(), "{task}");
        task
    }

    async fn report(&self, task: &Value, outcome: &str, mut body: Value) -> Value {
        body["lease_owner"] = task["lease_owner"].clone();
        body["activity_attempt_id"] = task["activity_attempt_id"].clone();
        let (status, answer) = request(&self.app, "POST",
            &format!("/api/worker/activity-tasks/{}/{outcome}", task["task_id"].as_str().unwrap()), body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    async fn fail(&self, task: &Value, extra: Value) -> Value {
        let mut failure = json!({"type":"ConnectionError","message":format!("refused in attempt {}", task["attempt_number"])});
        failure.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.report(task, "fail", json!({"failure":failure})).await
    }

    async fn complete(&self, task: &Value) -> Value {
        self.report(task, "complete", json!({"result":envelope(Payload::Long(1))})).await
    }

    /// Fails attempts `from..=to`.
    async fn fail_through(&self, from: i64, to: i64) {
        for attempt in from..=to {
            let task = self.claim().await;
            assert_eq!(task["attempt_number"], attempt, "{task}");
            self.fail(&task, json!({})).await;
        }
    }

    async fn until(&self, kind: &str) -> Value {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let history = self.history().await;
            if !events(&history, kind).is_empty() {
                return history;
            }
            assert!(tokio::time::Instant::now() < deadline, "no {kind}: {history}");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }
}

// The code named no policy, so history names none. The policy in force
// stands beside it, and the worker gets it with each task.
#[tokio::test]
async fn an_activity_without_a_policy_is_retried_with_growing_waits() {
    let case = Case::with("no-policy", json!([act(json!({}))])).await;
    let history = case.history().await;
    let scheduled = &events(&history, "ActivityScheduled")[0]["activity"];
    assert!(scheduled.get("retry_policy").is_none(), "{scheduled}");
    assert_eq!(scheduled["effective_retry_policy"]["max_attempts"], Value::Null, "{scheduled}");
    assert_eq!(scheduled["effective_retry_policy"]["backoff_seconds"], json!(WAITS), "{scheduled}");
    for attempt in 1..=10 {
        let task = case.claim().await;
        assert_eq!(task["attempt_number"], attempt);
        assert_eq!(task["retry_policy"].get("max_attempts"), Some(&Value::Null), "{task}");
        let answer = case.fail(&task, json!({})).await;
        assert!(answer["next_task_id"].is_string(), "{answer}");
        assert_eq!(poll(&case.app, "worker", "workflow").await, Value::Null, "the workflow waits for the outcome");
    }
    let history = case.history().await;
    let waits: Vec<_> = events(&history, "ActivityRetryScheduled").iter().map(|retry| retry["retry_backoff_seconds"].as_i64().unwrap()).collect();
    assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 100, 100, 100]);
    let retry = events(&history, "ActivityRetryScheduled")[9];
    assert_eq!(retry.get("max_attempts"), Some(&Value::Null), "{retry}");
}

// Ten attempts one by one, then only the last one, and the end of the
// activity says how many there were and what the last error was.
#[tokio::test]
async fn history_keeps_the_first_ten_attempts_and_the_last() {
    let case = Case::with("long-row", json!([act(json!({}))])).await;
    case.fail_through(1, 10).await;
    let ten = case.history().await.as_array().unwrap().len();
    case.fail_through(11, 34).await;
    assert_eq!(case.history().await.as_array().unwrap().len(), ten, "later attempts add no events");
    // What a person sees meanwhile comes from the activity's own record.
    let run = case.started["run_id"].as_str().unwrap();
    let (status, listed) = request(&case.app, "GET", &format!("/api/workflows/long-row/runs/{run}/activities"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let shown = &listed["activities"][0];
    assert_eq!((shown["status"].clone(), shown["attempt_count"].clone(), shown["last_failure"]["message"].clone()),
        (json!("pending"), json!(34), json!("refused in attempt 34")), "{shown}");
    assert!(shown["last_failure"]["next_attempt_at"].is_string(), "{shown}");
    assert_eq!(shown["retry_policy"].get("max_attempts"), Some(&Value::Null), "{shown}");
    let summary = run_observation_active_summaries::observe(&case.app, "default", &case.started).await;
    let wait = &summary["current_waits"]["waits"][0];
    assert_eq!((wait["kind"].clone(), wait["attempt_number"].clone()), (json!("activity_retry"), json!(35)), "{summary}");
    assert_eq!(wait["last_failure"], shown["last_failure"], "{summary}");
    let (_, described) = request(&case.app, "GET", &format!("/api/workflows/long-row/runs/{run}"), Value::Null).await;
    let retrying = &described["retrying_activities"][0];
    assert_eq!((retrying["attempt_count"].clone(), retrying["max_attempts"].clone(), retrying["last_failure"].clone()),
        (json!(34), Value::Null, shown["last_failure"].clone()), "{described}");
    let (_, debug) = request(&case.app, "GET", &format!("/api/workflows/long-row/runs/{run}/debug"), Value::Null).await;
    assert_eq!(debug["pending_activities"][0]["last_failure"], shown["last_failure"], "{debug}");
    let task = case.claim().await;
    let (_, listed) = request(&case.app, "GET", &format!("/api/workflows/long-row/runs/{run}/activities"), Value::Null).await;
    let shown = &listed["activities"][0];
    assert_eq!((shown["status"].clone(), shown["attempt_count"].clone()), (json!("running"), json!(35)), "{shown}");
    assert!(shown["last_failure"].get("next_attempt_at").is_none(), "{shown}");
    assert_eq!((task["attempt_number"].clone(), task["arguments"].clone()), (json!(35), envelope(Payload::Array(vec![Payload::Long(7)]))));
    case.complete(&task).await;

    let history = case.history().await;
    assert_eq!(history.as_array().unwrap().len(), ten + 2, "{history}");
    let sequences: Vec<_> = history.as_array().unwrap().iter().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(sequences, (1..=sequences.len() as i64).collect::<Vec<_>>());
    let started = events(&history, "ActivityStarted");
    assert_eq!(started.iter().map(|start| start["attempt_number"].as_i64().unwrap()).collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 35]);
    assert_eq!(started[10]["attempts_not_recorded"], json!({"first":11,"last":34}));
    assert_eq!(started[10]["activity"]["arguments"], started[9]["activity"]["arguments"]);
    let completed = events(&history, "ActivityCompleted")[0];
    assert_eq!(completed["activity"]["attempt_count"], 35, "{completed}");
    assert_eq!((completed["last_failure"]["attempt"].clone(), completed["last_failure"]["message"].clone(), completed["last_failure"]["type"].clone()),
        (json!(34), json!("refused in attempt 34"), json!("ConnectionError")), "{completed}");
    assert!(poll(&case.app, "worker", "workflow").await["task_id"].is_string());
    // The first and the latest ten keep their rows.
    for table in ["activity_attempts", "workflow_tasks WHERE task_type='activity'"] {
        let rows = count(&case.database, format!("SELECT COUNT(*) FROM {table}")).await;
        assert!((20..=22).contains(&rows), "{table}: {rows}");
    }
}

#[tokio::test]
async fn a_written_policy_keeps_its_number_and_the_same_history() {
    let case = Case::with("written", json!([act(json!({"retry_policy":{"max_attempts":12,"backoff_seconds":[0]}}))])).await;
    let scheduled = case.history().await;
    let scheduled = &events(&scheduled, "ActivityScheduled")[0]["activity"];
    assert_eq!((scheduled["retry_policy"]["max_attempts"].clone(), scheduled.get("effective_retry_policy")), (json!(12), None));
    case.fail_through(1, 12).await;
    let history = case.history().await;
    let failed = events(&history, "ActivityFailed")[0];
    assert_eq!((failed["attempt_number"].clone(), failed["message"].clone(), failed["last_failure"]["attempt"].clone()),
        (json!(12), json!("refused in attempt 12"), json!(11)), "{failed}");
    assert_eq!(events(&history, "ActivityStarted").len(), 11);
    assert_eq!(events(&history, "ActivityRetryScheduled").len(), 10);
}

#[tokio::test]
async fn one_attempt_and_errors_that_are_final_stay_so() {
    for (name, policy, failure) in [
        ("once", json!({"max_attempts":1}), json!({})),
        ("final", Value::Null, json!({"non_retryable":true})),
        ("named", json!({"non_retryable_error_types":["CardDeclined"]}), json!({"type":"CardDeclined"})),
    ] {
        let case = Case::with(name, json!([act(json!({"retry_policy":policy}))])).await;
        let task = case.claim().await;
        case.fail(&task, failure).await;
        assert_eq!(events(&case.history().await, "ActivityFailed").len(), 1, "{name}");
        assert!(poll(&case.app, "worker", "workflow").await["task_id"].is_string(), "{name}");
    }
}

#[tokio::test]
async fn a_policy_without_a_number_has_no_limit() {
    let case = Case::with("partial", json!([act(json!({"start_to_close_timeout":30,"retry_policy":{"non_retryable_error_types":["CardDeclined"]}}))])).await;
    let scheduled = case.history().await;
    let named = &events(&scheduled, "ActivityScheduled")[0]["activity"]["retry_policy"];
    assert_eq!((&named["non_retryable_error_types"], &named["start_to_close_timeout"]), (&json!(["CardDeclined"]), &json!(30)));
    assert!(named.get("max_attempts").is_none() && named.get("backoff_seconds").is_none(), "{named}");
    case.fail_through(1, 3).await;
    let task = case.claim().await;
    case.fail(&task, json!({"type":"CardDeclined"})).await;
    let history = case.history().await;
    assert_eq!(events(&history, "ActivityFailed")[0]["attempt_number"], 4);
}

// A worker that runs out of memory each time reports no error. The waits
// grow all the same, and what's left says so.
#[tokio::test]
async fn a_worker_that_dies_each_time_is_not_replaced_at_once() {
    let case = Case::with("dying", json!([act(json!({}))])).await;
    for attempt in 1..=14 {
        let task = case.claim().await;
        assert_eq!(task["attempt_number"], attempt, "{task}");
        case.database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at={LONG_AGO} WHERE id='{}'",
            task["task_id"].as_str().unwrap()))).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while count(&case.database, "SELECT COUNT(*) FROM activity_executions WHERE status='pending'".into()).await == 0 {
            assert!(tokio::time::Instant::now() < deadline, "attempt {attempt} never settled");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        // Not before its wait is over.
        assert_eq!(poll(&case.app, "worker", "activity").await, Value::Null, "attempt {attempt}");
    }
    let history = case.history().await;
    let waits: Vec<_> = events(&history, "ActivityRetryScheduled").iter().map(|retry| retry["retry_backoff_seconds"].as_i64().unwrap()).collect();
    assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 100, 100, 100]);
    let task = case.claim().await;
    case.complete(&task).await;
    let history = case.history().await;
    let failure = &events(&history, "ActivityCompleted")[0]["last_failure"];
    assert_eq!((failure["kind"].clone(), failure["type"].clone(), failure["attempt"].clone()), (json!("worker_lost"), json!("lease_expired"), json!(14)));
    assert_eq!(failure["message"], "The Server lost contact with the worker that ran activity act (attempt 14).");
}

// The step before failed for good, so the workflow undoes the first one.
// The undoing survives short faults without a policy of its own.
#[tokio::test]
async fn a_compensation_is_retried_until_it_succeeds() {
    let case = Case::with("saga", json!([act(json!({}))])).await;
    let task = case.claim().await;
    case.fail(&task, json!({"non_retryable":true})).await;
    let workflow = poll(&case.app, "worker", "workflow").await;
    let undo = json!({"type":"schedule_activity","activity_type":"undo","arguments":envelope(Payload::Array(vec![]))});
    assert_eq!(finish_task(&case.app, &workflow, json!([undo])).await.0, StatusCode::OK);
    case.fail_through(1, 4).await;
    assert_eq!(poll(&case.app, "worker", "workflow").await, Value::Null);
    let task = case.claim().await;
    assert_eq!(task["activity_type"], "undo");
    case.complete(&task).await;
    assert!(poll(&case.app, "worker", "workflow").await["task_id"].is_string());
}

fn member(mut command: Value, index: usize) -> Value {
    let entry = json!({"parallel_group_id":"parallel-activities:1:2","parallel_group_kind":"activity",
        "parallel_group_base_sequence":1,"parallel_group_size":2,"parallel_group_index":index});
    command.as_object_mut().unwrap().extend(entry.as_object().unwrap().clone());
    command["parallel_group_path"] = json!([entry]);
    command
}

#[tokio::test]
async fn a_group_waits_for_a_member_that_is_retried() {
    let mut other = act(json!({}));
    other["activity_type"] = json!("other");
    let case = Case::with("group", json!([member(act(json!({})), 0), member(other, 1)])).await;
    let (mut done, mut failures) = (0, 0);
    while done < 2 {
        let task = case.claim().await;
        if task["activity_type"] == "act" && failures < 12 {
            case.fail(&task, json!({})).await;
            failures += 1;
        } else {
            case.complete(&task).await;
            done += 1;
        }
        if done < 2 {
            assert_eq!(poll(&case.app, "worker", "workflow").await, Value::Null, "after {failures} failures");
        }
    }
    assert!(poll(&case.app, "worker", "workflow").await["task_id"].is_string());
    let history = case.history().await;
    assert_eq!((events(&history, "ActivityCompleted").len(), events(&history, "ActivityStarted").len()), (2, 12), "{history}");
}

#[tokio::test]
async fn a_standalone_activity_without_a_policy_is_retried() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!([]), json!(["act"])).await;
    let (status, started) = request(&app, "POST", "/api/activities", json!({"activity_id":"alone","activity_type":"act","task_queue":"test"})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let case = Case { database, app, started: json!({"workflow_id":"alone","run_id":started["workflow_run_id"]}) };
    case.fail_through(1, 12).await;
    let (_, shown) = request(&case.app, "GET", "/api/activities/alone", Value::Null).await;
    assert_eq!((shown["activity_status"].clone(), shown["attempt_count"].clone(), shown["last_failure"]["message"].clone()),
        (json!("pending"), json!(12), json!("refused in attempt 12")), "{shown}");
    assert!(shown["last_failure"]["next_attempt_at"].is_string(), "{shown}");
    let task = case.claim().await;
    case.complete(&task).await;
    assert_eq!(events(&case.history().await, "WorkflowCompleted").len(), 1);
}

// The time for the whole activity is the limit, also between two attempts.
#[tokio::test]
async fn an_overall_time_limit_ends_the_retries() {
    let case = Case::with("deadline", json!([act(json!({"schedule_to_close_timeout":3600}))])).await;
    case.fail_through(1, 13).await;
    case.database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_executions SET schedule_to_close_deadline_at={LONG_AGO}"))).await;
    let history = case.until("ActivityTimedOut").await;
    let ended = events(&history, "ActivityTimedOut")[0];
    assert_eq!((ended["timeout_kind"].clone(), ended["last_failure"]["message"].clone(), ended["activity"]["attempt_count"].clone()),
        (json!("schedule_to_close"), json!("refused in attempt 13"), json!(13)), "{ended}");
    // The last attempt and the retry that no longer came are both there.
    assert_eq!(events(&history, "ActivityStarted")[10]["attempt_number"], 13);
    assert_eq!(events(&history, "ActivityRetryScheduled")[10]["retry_after_attempt"], 13);
    assert!(poll(&case.app, "worker", "workflow").await["task_id"].is_string());
    case.due().await;
    assert_eq!(poll(&case.app, "worker", "activity").await, Value::Null);
}

#[tokio::test]
async fn a_cancellation_ends_the_wait_for_the_next_attempt() {
    for attempts in [2, 13] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        let registered = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test",
            "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":["cooperative_cancellation"]}), "1.20").await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        let started = start(&app, "stop").await;
        let task = cooperative_poll(&app, "workflow").await;
        let scheduled = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            completion(&task, json!([act(json!({}))])), "1.20").await;
        assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
        let case = Case { database, app, started };
        for _ in 0..attempts {
            case.due().await;
            let task = cooperative_poll(&case.app, "activity").await;
            case.fail(&task, json!({})).await;
        }
        let (status, body) = request(&case.app, "POST", "/api/workflows/stop/request-cancellation", json!({"cleanup_timeout_seconds":60})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let request_id = body["cancellation_request"]["request_id"].clone();
        let resumed = cooperative_poll(&case.app, "workflow").await;
        let base = format!("/api/worker/workflow-tasks/{}", resumed["task_id"].as_str().unwrap());
        let owned = |extra: Value| {
            let mut body = json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"]});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            body
        };
        let delivered = request_protocol(&case.app, "POST", &format!("{base}/deliver-cancellation"),
            owned(json!({"request_id":request_id,"sequence":1,"call_kind":"activity"})), "1.20").await;
        assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
        case.due().await;
        assert_eq!(cooperative_poll(&case.app, "activity").await, Value::Null, "after {attempts} attempts");
        let history = case.history().await;
        let cancelled = events(&history, "ActivityCancelled")[0];
        assert_eq!(cancelled["last_failure"]["attempt"], attempts, "{cancelled}");
        assert_eq!(events(&history, "ActivityStarted").last().unwrap()["attempt_number"], attempts);
        assert_eq!(events(&history, "ActivityRetryScheduled").last().unwrap()["retry_after_attempt"], attempts);
    }
}

// Progress of an attempt that history doesn't hold still reaches the next.
#[tokio::test]
async fn heartbeat_details_survive_after_the_tenth_attempt() {
    let case = Case::with("progress", json!([act(json!({}))])).await;
    case.fail_through(1, 11).await;
    let (status, _) = request(&case.app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":["activity_heartbeat_resume"]})).await;
    assert_eq!(status, StatusCode::CREATED);
    let task = case.claim().await;
    let before = case.history().await.as_array().unwrap().len();
    for page in [1, 2] {
        case.report(&task, "heartbeat", json!({"details":{"page":page}})).await;
    }
    case.report(&task, "heartbeat", json!({})).await;
    case.fail(&task, json!({})).await;
    assert_eq!(case.history().await.as_array().unwrap().len(), before);
    let next = case.claim().await;
    assert_eq!(next["last_heartbeat_details"], json!({"page":2}), "{next}");
    case.complete(&next).await;
}

// What was scheduled before the upgrade keeps its one attempt, or its
// number, and its whole history.
#[tokio::test]
async fn an_activity_scheduled_before_the_upgrade_keeps_its_policy() {
    let case = Case::with("older", json!([act(json!({"retry_policy":{"max_attempts":13,"backoff_seconds":[0]}}))])).await;
    case.database.execute("UPDATE activity_executions SET activity_options=NULL").await;
    case.fail_through(1, 13).await;
    let history = case.history().await;
    assert_eq!((events(&history, "ActivityStarted").len(), events(&history, "ActivityFailed").len()), (13, 1));
    let case = Case::with("oldest", json!([act(json!({}))])).await;
    case.database.execute("UPDATE activity_executions SET activity_options=NULL,retry_policy=NULL").await;
    let task = case.claim().await;
    case.fail(&task, json!({})).await;
    assert_eq!(events(&case.history().await, "ActivityFailed").len(), 1);
}

// A step that needed more attempts than history holds is a finished step
// like any other when its run is redriven.
#[tokio::test]
async fn a_redrive_keeps_a_step_that_took_more_than_ten_attempts() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act","other"],
        "workflow_definition_fingerprints":{"echo":redrive::FINGERPRINT}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let started = start(&app, "redriven").await;
    let case = Case { database, app, started };
    let turn = async |commands: Value| {
        let task = poll(&case.app, "worker", "workflow").await;
        let (status, body) = finish_task(&case.app, &task, commands).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    turn(json!([act(json!({}))])).await;
    case.fail_through(1, 12).await;
    case.complete(&case.claim().await).await;
    turn(json!([act(json!({"activity_type":"other","retry_policy":{"max_attempts":1}}))])).await;
    let last = case.claim().await;
    case.fail(&last, json!({})).await;
    turn(json!([{"type":"fail_workflow","message":"gave up","failed_step_sequence":2,
        "failed_activity_execution_id":last["activity_execution_id"]}])).await;
    let run = case.started["run_id"].as_str().unwrap();
    let (status, accepted) = request(&case.app, "POST", &format!("/api/workflows/redriven/runs/{run}/redrive"), json!({})).await;
    assert!(status.is_success(), "{accepted}");
    let resumed = poll(&case.app, "worker", "workflow").await;
    let kept = resumed["history_events"].as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityCompleted").count();
    assert_eq!(kept, 1, "{resumed}");
}

// The operator's default for the whole Server. One attempt is recorded as it
// was before: without a policy.
#[tokio::test]
async fn the_operator_can_set_the_default() {
    for (default, attempts) in [(1, 1), (3, 3)] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap().with_activity_default_attempts(Some(default)));
        register(&app, "worker", json!(["echo"]), json!(["act"])).await;
        let started = start(&app, "default").await;
        let task = poll(&app, "worker", "workflow").await;
        let (status, body) = finish_task(&app, &task, json!([act(json!({}))])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let case = Case { database, app, started };
        case.fail_through(1, attempts).await;
        let history = case.history().await;
        assert_eq!((events(&history, "ActivityRetryScheduled").len() as i64, events(&history, "ActivityFailed").len()), (attempts - 1, 1), "{history}");
        let recorded = &events(&history, "ActivityScheduled")[0]["activity"];
        assert!(recorded.get("retry_policy").is_none_or(Value::is_null), "{recorded}");
        assert_eq!(recorded.get("effective_retry_policy").is_some(), default > 1, "{recorded}");
    }
}
