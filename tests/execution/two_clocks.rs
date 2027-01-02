//! Two Servers share a database, and their clocks are three seconds apart. One
//! hands out what is due, the other one gets the worker's answer, in both
//! directions. Whatever one Server has found due is due for the other one, too:
//! otherwise the task is used up, and nothing wakes the run again.
use super::prepared_local_activities::{PREPARED, descriptor, operate, prepare};
use super::steps_before_cancellation::{call, clean, completes, condition, payloads};
use super::*;
use durable_workflow_server::runtime::simulation;

const APART_MS: i64 = 3_000;
/// How long everything here waits, in seconds: longer than the clocks are apart.
const PAUSE: i64 = 5;

struct Lab {
    database: TestDatabase,
    runtime: durable_workflow_server::runtime::Runtime,
    app: Router,
    /// What the test has let pass.
    passed_ms: i64,
    hands_out_ms: i64,
    answers_ms: i64,
}

impl Lab {
    async fn open(hands_out_ms: i64, answers_ms: i64) -> Self {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let lab = Self { app: router(runtime.clone()), database, runtime, passed_ms: 0, hands_out_ms, answers_ms };
        lab.answering();
        let (status, body) = request_protocol(&lab.app, "POST", "/api/worker/register",
            json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
                "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation","workflow_updates","local_activities",PREPARED],
                "workflow_command_contracts":{"echo":{"updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[]}]}}}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        lab
    }

    async fn close(self) {
        simulation::reset();
        self.runtime.close().await;
        self.database.remove().await;
    }

    fn answering(&self) {
        simulation::set_clock_offset_ms(self.passed_ms + self.answers_ms);
    }

    /// The next task of this kind, from the Server that hands out. The other one
    /// then has the clock again.
    async fn handed(&mut self, kind: &str) -> Value {
        for _ in 0..40 {
            let (status, body) = request(&self.app, "POST", "/api/worker/heartbeat", json!({"worker_id":"cleanup-worker"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            simulation::set_clock_offset_ms(self.passed_ms + self.hands_out_ms);
            self.runtime.simulation_maintenance_tick().await.unwrap();
            let task = cooperative_poll(&self.app, kind).await;
            self.answering();
            if task.is_object() {
                return task;
            }
            self.passed_ms += 500;
        }
        let (_, runs) = request(&self.app, "GET", "/api/workflows?status=running", Value::Null).await;
        panic!("the run stands still: no {kind} task in {runs}");
    }

    async fn start(&self, workflow: &str) -> Value {
        start(&self.app, workflow).await["run_id"].clone()
    }

    /// The run ends with its next task, and each of `kinds` is in its history
    /// once.
    async fn ends(&mut self, workflow: &str, run: &Value, kinds: &[&str]) {
        let task = self.handed("workflow").await;
        assert_eq!(&task["run_id"], run, "{task}");
        let done = completes(&self.app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!(done["run_status"], "completed", "{done}");
        let history = run_history(&self.app, &json!(workflow), run).await;
        for kind in kinds {
            assert_eq!(payloads(&history, kind).len(), 1, "{workflow}: {kind} in {history}");
        }
    }
}

/// Makes the run's finished workflow tasks look as if a slower Server had handed
/// them out, after a faster one had made `older`: they all have the time of the
/// run's last event then, and the older task has the highest ID.
pub(super) async fn from_two_servers(database: &TestDatabase, older: &Value) {
    let older = older["task_id"].as_str().unwrap();
    let highest = format!("7{}", &older[1..]);
    let payload = match database {
        TestDatabase::Postgres { .. } => format!("REPLACE(payload::text,'{older}','{highest}')::json"),
        _ => format!("REPLACE(payload,'{older}','{highest}')"),
    };
    const REST: &str = "workflow_run_id,namespace,task_type,type,status,queue,available_at,leased_at,lease_owner,attempt_count,created_at,updated_at";
    database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_tasks(id,payload,{REST}) SELECT '{highest}',{payload},{REST} FROM workflow_tasks WHERE id='{older}'"))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET leased_at='2026-01-01 00:00:00' WHERE task_type='workflow' AND status='completed' \
        AND workflow_run_id IN (SELECT * FROM (SELECT workflow_run_id FROM workflow_tasks WHERE id='{older}') AS run)"))).await;
}

async fn fails(app: &Router, activity: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"],
            "failure":{"type":"Boom","message":"again"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn everything_due(hands_out_ms: i64, answers_ms: i64) {
    let mut lab = Lab::open(hands_out_ms, answers_ms).await;
    let app = lab.app.clone();
    let retried = json!({"max_attempts":2,"backoff_seconds":[PAUSE]});

    let run = lab.start("activity").await;
    let mut activity = clean();
    activity["retry_policy"] = retried.clone();
    completes(&app, &lab.handed("workflow").await, json!([activity])).await;
    fails(&app, &lab.handed("activity").await).await;
    let second = lab.handed("activity").await;
    assert_eq!(second["attempt_number"], 2, "{second}");
    redrive::complete_activity(&app, &second).await;
    lab.ends("activity", &run, &["ActivityRetryScheduled", "ActivityCompleted"]).await;

    let run = lab.start("local").await;
    let shape = || descriptor(json!({"retry_policy":retried}));
    let task = lab.handed("workflow").await;
    let (status, first) = prepare(&app, &task, 1, "first", shape()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, body) = operate(&app, &task, &first["activity_attempt_id"], "outcome", json!({"report":{"outcome":"failed","message":"again"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = lab.handed("workflow").await;
    let (status, second) = prepare(&app, &task, 1, "second", shape()).await;
    assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{second}");
    let (status, body) = operate(&app, &task, &second["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"completed","result":envelope(Payload::Null)}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    completes(&app, &task, json!([{"type":"start_timer","delay_seconds":PAUSE}])).await;
    lab.ends("local", &run, &["ActivityRetryScheduled", "ActivityCompleted", "TimerFired"]).await;

    let run = lab.start("condition").await;
    let mut wait = condition();
    wait["timeout_seconds"] = json!(PAUSE);
    completes(&app, &lab.handed("workflow").await, json!([wait])).await;
    lab.ends("condition", &run, &["TimerFired"]).await;

    let run = lab.start("signal").await;
    completes(&app, &lab.handed("workflow").await, json!([{"type":"open_signal_wait","signal_name":"go","timeout_seconds":PAUSE}])).await;
    lab.ends("signal", &run, &["TimerFired"]).await;

    // Nobody takes the activity in time.
    let run = lab.start("late").await;
    let mut activity = clean();
    activity["schedule_to_start_timeout"] = json!(PAUSE);
    completes(&app, &lab.handed("workflow").await, json!([activity.clone()])).await;
    lab.ends("late", &run, &["ActivityTimedOut"]).await;

    // Or just in time. By the other clock it may be too late already.
    let run = lab.start("in-time").await;
    completes(&app, &lab.handed("workflow").await, json!([activity])).await;
    lab.passed_ms += (PAUSE - 1) * 1_000 + (answers_ms - hands_out_ms).min(0);
    redrive::complete_activity(&app, &lab.handed("activity").await).await;
    lab.ends("in-time", &run, &["ActivityCompleted"]).await;

    // A workflow task that failed comes again after a pause.
    let run = lab.start("failed-task").await;
    let task = lab.handed("workflow").await;
    let (status, body) = call(&app, &task, "fail", json!({"failure":{"type":"Boom","message":"again"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    lab.ends("failed-task", &run, &[]).await;

    // An update comes right after the cancellation, before the workflow knows of
    // that one. It's still handed out.
    let run = lab.start("update").await;
    completes(&app, &lab.handed("workflow").await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    let (status, body) = request(&app, "POST", "/api/workflows/update/cancel", json!({"reason":"stop","cleanup_timeout_seconds":300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = request(&app, "POST", "/api/workflows/update/update/set", json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lab.handed("workflow").await;
    let history = run_history(&app, &json!("update"), &run).await;
    assert_eq!(payloads(&history, "UpdateApplied").len(), 1, "{history}");
    let (status, body) = request(&app, "POST", "/api/workflows/update/terminate", json!({})).await;
    assert!(status.is_success(), "{body}");

    // A cancelled scope waits for a child that needs longer for its cleanup than
    // the scope waits. Then the workflow does its own cleanup, and for that it
    // needs its cancellation.
    let run = lab.start("scope").await;
    let task = lab.handed("workflow").await;
    let (status, scope) = call(&app, &task, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await;
    assert_eq!(status, StatusCode::OK, "{scope}");
    completes(&app, &task, json!([scope_execution::child(scope["scope_id"].as_str().unwrap(), "wait_cancellation_completed")])).await;
    let (status, body) = request(&app, "POST", "/api/workflows/scope/cancel", json!({"reason":"stop","cleanup_timeout_seconds":30})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = lab.handed("workflow").await;
    let history = run_history(&app, &json!("scope"), &run).await;
    let boundary = json!({"scope_id":scope["scope_id"],"request_id":payloads(&history, "CancellationScopeRequested")[0]["request_id"],"sequence":2,"call_kind":"child"});
    let (status, body) = call(&app, &task, "cancellation-scopes/prepare", boundary.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&app, &task, "cancellation-scopes/deliver", boundary.clone()).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_scope_child_completion_not_established")), "{body}");
    let (status, body) = call(&app, &task, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = lab.handed("workflow").await;
    let (status, body) = call(&app, &task, "cancellation-scopes/deliver", boundary).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    completes(&app, &task, json!([clean()])).await;
    redrive::complete_activity(&app, &lab.handed("activity").await).await;
    let task = lab.handed("workflow").await;
    completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    let history = run_history(&app, &json!("scope"), &run).await;
    assert_eq!((payloads(&history, "ActivityCompleted").len(), &payloads(&history, "WorkflowCancelled")[0]["cancellation_cleanup"]["outcome"]),
        (1, &json!("completed")), "{history}");

    // Each time of a schedule starts one run, whichever Server sees it first.
    let (status, body) = request(&app, "POST", "/api/schedules", json!({"schedule_id":"often","spec":{"intervals":[{"every":"PT5S"}],"timezone":"UTC"},
        "overlap_policy":"allow_all","jitter_seconds":0,"action":{"workflow_type":"echo","task_queue":"test"}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (began, mut starts) = (lab.passed_ms, Vec::new());
    for _ in 0..4 {
        let task = lab.handed("workflow").await;
        completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        lab.runtime.simulation_maintenance_tick().await.unwrap();
        starts.push(task["workflow_id"].clone());
    }
    starts.sort_by_key(Value::to_string);
    starts.dedup();
    assert_eq!(starts.len(), 4, "{starts:?}");
    assert!(lab.passed_ms - began >= 3 * PAUSE * 1_000 - APART_MS - 500, "four starts in {} ms", lab.passed_ms - began);
    lab.close().await;
}

#[tokio::test]
async fn what_a_faster_server_finds_due_is_due() {
    if server_windows("two_clocks::what_a_faster_server_finds_due_is_due") {
        everything_due(APART_MS, 0).await;
    }
}

#[tokio::test]
async fn what_a_slower_server_finds_due_is_due() {
    if server_windows("two_clocks::what_a_slower_server_finds_due_is_due") {
        everything_due(0, APART_MS).await;
    }
}
