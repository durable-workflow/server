//! A worker registers an ID that still holds activity leases (Server #2033).
//! The Server can't tell a restarted process from the same process coming back
//! after an outage, or from a second live process under one ID. So a started
//! attempt keeps its lease: whoever is running it can still report it, with
//! the token it started with or the worker's new one, and when the lease ends
//! without a result the activity's retry policy decides. Workflow tasks and
//! deliveries that were never admitted return to the queue at once.
//! `formal_leases.rs` drives the same rules from the lease model.
use super::*;

const DELIVERY: &str = "activity_delivery_release_v1";
/// What recovering the worker's workflow lease makes of its registration.
const SUPERSEDE: &str = "UPDATE dw_worker_registration_incarnations SET status='superseded',finished_at=created_at WHERE worker_id='worker'";
const EXPIRE: &str = "UPDATE workflow_tasks SET lease_expires_at='2020-01-02 03:04:05.000000' WHERE status='leased'";
const LEASED: &str = "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='activity' AND status='leased'";

fn event<'a>(events: &'a [Value], kind: &str) -> &'a Value {
    events.iter().find(|event| event["event_type"] == kind).unwrap_or_else(|| panic!("no {kind}: {events:?}"))
}

fn kinds(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["event_type"] == kind).count()
}

async fn history(app: &Router, started: &Value) -> Vec<Value> {
    run_history(app, &started["workflow_id"], &started["run_id"]).await.as_array().unwrap().clone()
}

fn retries(max_attempts: u32) -> Value {
    json!({"max_attempts":max_attempts,"backoff_seconds":[0]})
}

/// Ends every lease and waits until the Server has settled the activities.
async fn leases_end(database: &TestDatabase) {
    database.execute(EXPIRE).await;
    settled(database).await;
}

async fn settled(database: &TestDatabase) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while task_retry::rows(database, LEASED).await > 0 {
        assert!(tokio::time::Instant::now() < deadline, "the expired activity wasn't settled");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// One registration of the worker ID `worker`: a process, or the same process
/// after it registered again. It proves each lease with a token. Like most
/// released SDKs it polls without one.
#[derive(Clone)]
struct Process<'a> {
    app: &'a Router,
    id: &'static str,
    token: Value,
    admits: bool,
}

impl<'a> Process<'a> {
    async fn start(app: &'a Router) -> Self {
        Self::register(app, "worker", true, json!([])).await
    }

    /// A worker that takes activities as started, without admitting them, as
    /// the TypeScript SDK does.
    async fn without_admission(app: &'a Router) -> Self {
        Self::register(app, "worker", false, json!([])).await
    }

    async fn register(app: &'a Router, id: &'static str, admits: bool, more: Value) -> Self {
        let mut capabilities = vec![json!("lease_registration_token")];
        if admits {
            capabilities.push(json!(DELIVERY));
        }
        capabilities.extend(more.as_array().unwrap().iter().cloned());
        let sessions = capabilities.iter().any(|capability| capability == "worker_sessions");
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":id,"task_queue":"test",
            "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":capabilities,
            "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":sessions,"minimum_protocol_version":"1.18"}}}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Self { app, id, token: body["registration_token"].clone(), admits }
    }

    async fn poll(&self, kind: &str, id: &str) -> Value {
        let (status, body) = request_protocol(self.app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
            json!({"worker_id":self.id,"task_queue":"test","timeout_seconds":0,"poll_request_id":id}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    }

    async fn send(&self, kind: &str, task: &Value, route: &str, mut body: Value) -> (StatusCode, Value) {
        body["registration_token"] = self.token.clone();
        body["lease_owner"] = json!(self.id);
        if kind == "activity" {
            body["activity_attempt_id"] = task["activity_attempt_id"].clone();
        }
        let path = format!("/api/worker/{kind}-tasks/{}/{route}", task["task_id"].as_str().unwrap());
        request_protocol(self.app, "POST", &path, body, "1.20").await
    }

    /// Reports a result; `true` when the Server recorded it.
    async fn completes(&self, task: &Value) -> bool {
        let (status, done) = self.send("activity", task, "complete", json!({"result":envelope(Payload::Null)})).await;
        assert_eq!(status.is_success(), done["recorded"] == true, "{done}");
        status.is_success()
    }

    /// Schedules `act` and returns its run and first delivery.
    async fn schedule(&self, workflow: &str, options: Value) -> (Value, Value) {
        let started = start(self.app, workflow).await;
        let task = self.poll("workflow", &format!("{workflow}-w")).await;
        assert_eq!(task["workflow_id"], started["workflow_id"], "{task}");
        let mut command = json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))});
        for (field, value) in options.as_object().into_iter().flatten() {
            command[field] = value.clone();
        }
        let (status, body) = self.send("workflow", &task, "complete", completion(&task, json!([command]))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let delivery = self.poll("activity", &format!("{workflow}-a")).await;
        assert_eq!(delivery["admission_required"] == true, self.admits, "{delivery}");
        (started, delivery)
    }

    /// Schedules `act` and starts running it.
    async fn begin(&self, workflow: &str, retry_policy: Value) -> (Value, Value) {
        let options = if retry_policy.is_null() { json!({}) } else { json!({"retry_policy":retry_policy}) };
        let (started, task) = self.schedule(workflow, options).await;
        self.admit(&task).await;
        (started, task)
    }

    async fn admit(&self, task: &Value) {
        if task["admission_required"] == true {
            let (status, admitted) = self.send("activity", task, "admit", json!({})).await;
            assert_eq!(status, StatusCode::OK, "{admitted}");
        }
    }

    async fn deregister(&self) -> (StatusCode, Value) {
        request_protocol(self.app, "POST", &format!("/api/worker/registrations/{}/deregister", self.id),
            json!({"registration_token":self.token}), "1.20").await
    }
}

const REPORTS: [&str; 5] = ["complete", "fail", "heartbeat", "renew-lease", "status"];

fn report(route: &str) -> Value {
    match route {
        "complete" => json!({"result":envelope(Payload::Null)}),
        "fail" => json!({"failure":{"type":"RuntimeException","message":"broken","non_retryable":true}}),
        _ => json!({}),
    }
}

/// Whether the answer says the attempt may go on, or that its end counted.
fn took(route: &str, status: StatusCode, answer: &Value) -> bool {
    status.is_success()
        && match route {
            "complete" | "fail" => answer["recorded"] == true,
            "heartbeat" => answer["heartbeat_recorded"] == true && answer["can_continue"] == true,
            "renew-lease" => answer["lease_renewed"] == true && answer["can_continue"] == true,
            _ => answer["can_continue"] == true,
        }
}

// ---------------------------------------------------------------- the lease

// Both tokens a released SDK may send work for every report of the attempt:
// the PHP, Python, Go and Rust processes keep the one they started with, and
// TypeScript sends its new one.
#[tokio::test]
async fn an_attempt_started_before_registering_again_is_reported_with_either_token() {
    for admits in [true, false] {
        for route in REPORTS {
            for sender in ["starting", "current"] {
                let case = format!("{route}-{sender}-{admits}");
                let database = TestDatabase::new().await;
                let app = router(database.open().await.unwrap());
                let old = Process::register(&app, "worker", admits, json!([])).await;
                let (started, task) = old.begin(&case, retries(1)).await;
                let before = history(&app, &started).await;

                let new = Process::register(&app, "worker", admits, json!([])).await;
                assert_ne!(old.token, new.token);
                assert_eq!(history(&app, &started).await, before, "{case}: registering records nothing");
                assert!(new.poll("activity", "again").await.is_null(), "{case}: the activity isn't delivered twice");

                let reporter = if sender == "starting" { &old } else { &new };
                let (status, answer) = reporter.send("activity", &task, route, report(route)).await;
                assert!(took(route, status, &answer), "{case}: {status} {answer}");
                if !matches!(route, "complete" | "fail") {
                    // The other token goes on where this one stopped.
                    let other = if sender == "starting" { &new } else { &old };
                    assert!(other.completes(&task).await, "{case}");
                }
                let events = history(&app, &started).await;
                let ending = if route == "fail" { "ActivityFailed" } else { "ActivityCompleted" };
                assert_eq!((kinds(&events, "ActivityStarted"), kinds(&events, ending)), (1, 1), "{case}: {events:?}");
                // Its end counts once, whichever token repeats it.
                for repeater in [&old, &new] {
                    assert!(!repeater.completes(&task).await, "{case}");
                }
                assert_eq!(history(&app, &started).await.len(), events.len(), "{case}");
                let resumed = new.poll("workflow", "resumed").await;
                assert_eq!(resumed["workflow_id"], started["workflow_id"], "{case}: {resumed}");
            }
        }
    }
}

// Renewing with either token moves the lease forward, so a long activity
// outlives any number of registrations.
#[tokio::test]
async fn either_token_renews_the_lease() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (_, task) = old.begin("renewed", retries(1)).await;
    let mut lease = String::new();
    let mut processes = vec![old.clone()];
    for _ in 0..3 {
        processes.push(Process::start(&app).await);
        for process in [&old, processes.last().unwrap()] {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let (status, renewed) = process.send("activity", &task, "renew-lease", json!({})).await;
            assert!(took("renew-lease", status, &renewed), "{renewed}");
            let until = renewed["lease_expires_at"].as_str().unwrap().to_owned();
            assert!(until > lease, "{until} after {lease}");
            lease = until;
        }
    }
    // The registrations in between started nothing and report nothing.
    for process in &processes[1..3] {
        let (status, refused) = process.send("activity", &task, "renew-lease", json!({})).await;
        assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("lease_credential_mismatch")), "{refused}");
    }
    assert!(old.completes(&task).await);
}

// Nothing reports for the attempt again: the process died. When the lease
// ends the retry policy decides, exactly as for any expired lease, and
// neither token reports the attempt any more.
#[tokio::test]
async fn a_lease_that_ends_after_a_restart_follows_the_retry_policy() {
    for (workflow, policy, allowed) in [("one-attempt", retries(1), 1), ("two-attempts", retries(2), 2)] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        let mut processes = vec![Process::start(&app).await];
        let (started, mut task) = processes[0].begin(workflow, policy).await;
        for attempt in 1..=allowed {
            assert_eq!(task["attempt_number"], attempt, "{workflow}: {task}");
            processes.push(Process::start(&app).await);
            let new = processes.last().unwrap();
            assert!(new.poll("activity", &format!("early-{attempt}")).await.is_null(), "{workflow}: the lease still runs");
            leases_end(&database).await;
            let events = history(&app, &started).await;
            for process in &processes {
                for route in ["complete", "fail", "heartbeat", "renew-lease"] {
                    let (status, late) = process.send("activity", &task, route, report(route)).await;
                    assert!(!took(route, status, &late), "{workflow} {route}: {late}");
                }
            }
            assert_eq!(history(&app, &started).await.len(), events.len(), "{workflow}: late reports record nothing");
            let next = new.poll("activity", &format!("next-{attempt}")).await;
            if attempt == allowed {
                assert!(next.is_null(), "{workflow}: {next}");
            } else {
                new.admit(&next).await;
                task = next;
            }
        }
        let events = history(&app, &started).await;
        assert_eq!(
            (kinds(&events, "ActivityStarted"), kinds(&events, "ActivityRetryScheduled"), kinds(&events, "ActivityFailed")),
            (allowed, allowed - 1, 1), "{workflow}: {events:?}"
        );
        // The workflow handles the failure in the new process.
        let resumed = processes.last().unwrap().poll("workflow", "resumed").await;
        assert_eq!(resumed["workflow_id"], started["workflow_id"], "{resumed}");
    }
}

// The retry waits out its backoff instead of running as soon as the lease
// ends.
#[tokio::test]
async fn a_retry_after_a_restart_waits_for_its_backoff() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (started, _) = old.begin("backoff", json!({"max_attempts":3,"backoff_seconds":[3600]})).await;
    let new = Process::start(&app).await;
    leases_end(&database).await;
    assert_eq!(kinds(&history(&app, &started).await, "ActivityRetryScheduled"), 1);
    assert!(new.poll("activity", "early").await.is_null(), "an hour of backoff remains");
}

// A heartbeat timeout ends the attempt of a dead process long before its
// lease does.
#[tokio::test]
async fn a_heartbeat_timeout_shortens_the_wait_after_a_restart() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (started, task) = old.schedule("heartbeats", json!({"heartbeat_timeout":1,"retry_policy":retries(2)})).await;
    old.admit(&task).await;
    let new = Process::start(&app).await;
    settled(&database).await;
    let second = new.poll("activity", "second").await;
    assert_eq!(second["attempt_number"], 2, "{second}");
    let events = history(&app, &started).await;
    assert_eq!(kinds(&events, "ActivityFailed"), 0, "{events:?}");
}

// Two live processes on one worker ID can replace each other in a loop.
// Nothing piles up, and the attempt goes on.
#[tokio::test]
async fn registering_in_a_loop_leaves_one_running_attempt() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (started, task) = old.begin("loop", retries(1)).await;
    let mut counts = Vec::new();
    for registrations in [1, 40] {
        for _ in 0..registrations {
            Process::start(&app).await;
        }
        counts.push((
            history(&app, &started).await.len(),
            task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_tasks").await,
            task_retry::rows(&database, "SELECT COUNT(*) FROM activity_attempts").await,
            task_retry::rows(&database, "SELECT COUNT(*) FROM activity_executions").await,
            task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_worker_registrations").await,
        ));
    }
    assert_eq!(counts[0], counts[1], "events, tasks, attempts, activities, registrations");
    assert!(old.completes(&task).await);
}

// ------------------------------------------- what the starting token opens

// A rolling deploy under a fixed worker ID: the new process registers while
// the old one is still running an activity. The old one finishes it; it can't
// take or finish anything the new process runs.
#[tokio::test]
async fn an_overlapping_deploy_lets_the_old_process_finish_only_its_own_activity() {
    for policy in [retries(1), retries(2)] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        let old = Process::start(&app).await;
        let (started, first) = old.begin("deploy", policy).await;
        let new = Process::start(&app).await;

        let (other, second) = new.begin("deploy-next", retries(1)).await;
        assert!(!old.completes(&second).await, "the new process's activity");
        // Naming its own attempt on another task opens nothing either.
        let mut crossed = second.clone();
        crossed["activity_attempt_id"] = first["activity_attempt_id"].clone();
        assert!(!old.completes(&crossed).await);
        assert!(new.completes(&second).await);

        assert!(old.completes(&first).await, "the old process's own activity");
        for run in [&started, &other] {
            let resumed = new.poll("workflow", run["workflow_id"].as_str().unwrap()).await;
            let finish = completion(&resumed, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]));
            let (status, refused) = old.send("workflow", &resumed, "complete", finish.clone()).await;
            assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("lease_credential_mismatch")), "{refused}");
            let (status, done) = new.send("workflow", &resumed, "complete", finish).await;
            assert_eq!(status, StatusCode::OK, "{done}");
        }
        for run in [&started, &other] {
            let events = history(&app, run).await;
            assert_eq!((kinds(&events, "ActivityStarted"), kinds(&events, "ActivityCompleted"), kinds(&events, "WorkflowCompleted")), (1, 1, 1));
        }
    }
}

// Another worker can read the task, the owner and the attempt, but its own
// token doesn't report them, before or after the owner registers again.
#[tokio::test]
async fn another_workers_token_never_reports_the_attempt() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let mut stranger = Process::register(&app, "stranger", true, json!([])).await;
    let (_, task) = old.begin("stranger", retries(1)).await;
    for registered_again in [false, true] {
        if registered_again {
            Process::start(&app).await;
        }
        for id in ["stranger", "worker"] {
            stranger.id = id;
            // Reading the status needs no token.
            for route in REPORTS.into_iter().filter(|route| *route != "status") {
                let (status, refused) = stranger.send("activity", &task, route, report(route)).await;
                assert!(!took(route, status, &refused), "{id} {route}: {refused}");
            }
        }
        let mut none = old.clone();
        none.token = Value::Null;
        let (status, refused) = none.send("activity", &task, "renew-lease", json!({})).await;
        assert!(!took("renew-lease", status, &refused), "{refused}");
    }
    assert!(old.completes(&task).await);
}

// A claim made by an earlier Server names no registration. The attempt keeps
// its lease as well, and only the worker's current token reports it.
#[tokio::test]
async fn a_claim_without_a_registration_accepts_only_the_current_token() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::without_admission(&app).await;
    let (started, task) = old.begin("before-upgrade", retries(1)).await;
    let strip = match &database {
        TestDatabase::Postgres { .. } => "UPDATE workflow_tasks SET payload=REPLACE(payload::text,'registration_digest','earlier_digest')::json WHERE status='leased'",
        _ => "UPDATE workflow_tasks SET payload=REPLACE(payload,'registration_digest','earlier_digest') WHERE status='leased'",
    };
    database.execute(strip).await;
    let new = Process::without_admission(&app).await;
    assert!(new.poll("activity", "again").await.is_null());
    assert!(!old.completes(&task).await);
    assert!(new.completes(&task).await);
    assert_eq!(kinds(&history(&app, &started).await, "ActivityCompleted"), 1);
}

// ------------------------------------------------ what returns to the queue

// A registration whose token is no longer the active one, because another
// worker recovered its workflow lease, still hands back what it never started,
// and the only attempt isn't spent.
#[tokio::test]
async fn an_unadmitted_delivery_returns_to_the_queue_at_once() {
    for superseded in [false, true] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        let old = Process::start(&app).await;
        let (started, first) = old.schedule("unadmitted", json!({})).await;
        if superseded {
            database.execute(SUPERSEDE).await;
        }
        let new = Process::start(&app).await;
        let second = new.poll("activity", "second").await;
        assert_eq!((second["admission_required"].clone(), second["attempt_number"].clone()), (json!(true), json!(1)), "{second}");
        let (status, refused) = old.send("activity", &first, "admit", json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        new.admit(&second).await;
        let (status, refused) = old.send("activity", &second, "admit", json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert!(!old.completes(&second).await);
        assert!(new.completes(&second).await);
        let events = history(&app, &started).await;
        assert_eq!((kinds(&events, "ActivityStarted"), kinds(&events, "ActivityFailed"), kinds(&events, "ActivityRetryScheduled")), (1, 0, 0));
    }
}

// A started activity on the same worker doesn't hold its workflow task back.
#[tokio::test]
async fn a_workflow_task_returns_to_the_queue_beside_a_running_activity() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (_, activity) = old.begin("beside", retries(1)).await;
    start(&app, "taken-back").await;
    let first = old.poll("workflow", "first").await;
    let new = Process::start(&app).await;
    let second = new.poll("workflow", "second").await;
    assert_eq!((second["task_id"].clone(), second["workflow_task_attempt"].clone()), (first["task_id"].clone(), json!(2)), "{second}");
    let finish = |task: &Value| completion(task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]));
    assert_eq!(old.send("workflow", &first, "complete", finish(&first)).await.0, StatusCode::CONFLICT);
    assert_eq!(new.send("workflow", &second, "complete", finish(&second)).await.0, StatusCode::OK);
    assert!(old.completes(&activity).await);
}

// The old process goes on polling without a token, so it can still be handed
// a delivery. When the Server refuses its admission or release because the
// reservation belongs to the new registration, the activity returns to the
// queue in the same request with no attempt used (Server #2201).
#[tokio::test]
async fn a_delivery_handed_to_the_replaced_process_is_offered_again() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let new = Process::start(&app).await;
    let (started, stray) = new.schedule("stray", json!({})).await;
    let (status, refused) = old.send("activity", &stray, "admit", json!({})).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("stale_activity_delivery")), "{refused}");
    let again = new.poll("activity", "again-after-admit").await;
    assert!(again.is_object(), "the activity should be offered immediately without waiting for lease expiry: {again}");
    assert_eq!(again["attempt_number"], 1, "{again}");
    let (status, refused) = old.send("activity", &again, "release", json!({})).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("stale_activity_delivery")), "{refused}");
    let taken = new.poll("activity", "again-after-release").await;
    assert!(taken.is_object(), "the activity should be offered immediately after release refusal: {taken}");
    assert_eq!(taken["attempt_number"], 1, "{taken}");
    new.admit(&taken).await;
    assert!(new.completes(&taken).await);
    let events = history(&app, &started).await;
    assert_eq!((kinds(&events, "ActivityStarted"), kinds(&events, "ActivityCompleted")), (1, 1));
}

// ------------------------------------ deregistration, removal, cancellation

// The new process stops cleanly while the old one still runs an activity.
// Its deregistration ends its own activity and leaves the old one's alone.
#[tokio::test]
async fn deregistration_ends_only_what_that_registration_started() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (left, first) = old.begin("left-over", retries(1)).await;
    let new = Process::start(&app).await;
    let (own, second) = new.begin("own", retries(1)).await;
    // The replaced registration has nothing left to deregister.
    let (status, stale) = old.deregister().await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    let (status, gone) = new.deregister().await;
    assert_eq!(status, StatusCode::OK, "{gone}");

    let events = history(&app, &own).await;
    assert_eq!(event(&events, "ActivityFailed")["payload"]["failure_reason"], "worker_deregistered");
    assert!(!new.completes(&second).await);
    assert_eq!(kinds(&history(&app, &left).await, "ActivityFailed"), 0);
    let (status, beat) = old.send("activity", &first, "heartbeat", json!({})).await;
    assert!(took("heartbeat", status, &beat), "{beat}");
    assert!(old.completes(&first).await);
}

// Without the old process either, the left-over attempt ends with its lease.
#[tokio::test]
async fn an_attempt_left_behind_by_a_deregistration_follows_its_policy() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (started, _) = old.begin("abandoned", retries(2)).await;
    let new = Process::start(&app).await;
    assert_eq!(new.deregister().await.0, StatusCode::OK);
    leases_end(&database).await;
    assert_eq!(kinds(&history(&app, &started).await, "ActivityRetryScheduled"), 1);
    let next = Process::start(&app).await;
    let second = next.poll("activity", "second").await;
    assert_eq!(second["attempt_number"], 2, "{second}");
}

// An operator who removes the worker removes all of it.
#[tokio::test]
async fn removing_the_worker_ends_every_attempt_under_its_id() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let (left, first) = old.begin("removed-old", retries(1)).await;
    let new = Process::start(&app).await;
    let (own, second) = new.begin("removed-new", retries(2)).await;
    let (status, removed) = request(&app, "DELETE", "/api/workers/worker", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(event(&history(&app, &left).await, "ActivityFailed")["payload"]["failure_reason"], "worker_deregistered");
    assert_eq!(kinds(&history(&app, &own).await, "ActivityRetryScheduled"), 1);
    assert!(!old.completes(&first).await);
    assert!(!new.completes(&second).await);
}

// A run cancelled or terminated under the left-over attempt fences both
// tokens, and the status request says why.
#[tokio::test]
async fn a_closed_run_fences_both_tokens() {
    for route in ["cancel", "terminate"] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        let old = Process::start(&app).await;
        let (started, task) = old.begin("closed", retries(5)).await;
        let new = Process::start(&app).await;
        if route == "cancel" {
            cancel_without_cleanup(&app, &database, "/api/workflows/closed", "done").await;
        } else {
            let (status, body) = request(&app, "POST", "/api/workflows/closed/terminate", json!({"reason":"done"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let before = history(&app, &started).await;
        for process in [&old, &new] {
            for report_route in REPORTS {
                let (status, answer) = process.send("activity", &task, report_route, report(report_route)).await;
                assert!(!took(report_route, status, &answer), "{route} {report_route}: {answer}");
            }
        }
        let third = Process::start(&app).await;
        assert!(third.poll("activity", "after").await.is_null());
        assert_eq!(history(&app, &started).await, before, "{route}: nothing more is recorded");
    }
}

// Cooperative cancellation reaches the left-over attempt: either token hears
// of the request and acknowledges the stop, and the run then goes on.
#[tokio::test]
async fn either_token_acknowledges_a_cancellation() {
    for sender in ["starting", "current"] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        let cooperative = json!(["cooperative_cancellation"]);
        let old = Process::register(&app, "worker", true, cooperative.clone()).await;
        let (started, task) = old.schedule("stopped",
            json!({"start_to_close_timeout":300,"cancellation_policy":"wait_cancellation_completed"})).await;
        old.admit(&task).await;
        let new = Process::register(&app, "worker", true, cooperative).await;
        let (status, requested) = request(&app, "POST", "/api/workflows/stopped/cancel",
            json!({"reason":"stop","cleanup_timeout_seconds":60})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
        let request_id = requested["cancellation_request"]["request_id"].clone();
        let deliver = json!({"request_id":request_id,"sequence":1,"call_kind":"activity"});
        let resumed = new.poll("workflow", "cancel").await;
        let mut body = deliver.clone();
        body["workflow_task_attempt"] = resumed["workflow_task_attempt"].clone();
        let (status, held) = new.send("workflow", &resumed, "deliver-cancellation", body).await;
        assert_eq!((status, held["reason"].clone()), (StatusCode::OK, json!("cancellation_waiting_for_activity")), "{held}");

        let (reporter, other) = if sender == "starting" { (&old, &new) } else { (&new, &old) };
        let (status, told) = reporter.send("activity", &task, "status", json!({})).await;
        assert_eq!((status, told["can_continue"].clone(), told["cancel_requested"].clone()), (StatusCode::OK, json!(false), json!(true)), "{told}");
        let (status, stopped) = reporter.send("activity", &task, "acknowledge-cancellation", json!({"request_id":request_id})).await;
        assert_eq!((status, stopped["acknowledged"].clone(), stopped["duplicate"].clone()), (StatusCode::OK, json!(true), json!(false)), "{stopped}");
        let (status, again) = other.send("activity", &task, "acknowledge-cancellation", json!({"request_id":request_id})).await;
        assert_eq!((status, again["duplicate"].clone()), (StatusCode::OK, json!(true)), "{again}");

        let resumed = new.poll("workflow", "after-stop").await;
        let mut body = deliver;
        body["workflow_task_attempt"] = resumed["workflow_task_attempt"].clone();
        let (status, delivered) = new.send("workflow", &resumed, "deliver-cancellation", body).await;
        assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
        assert_eq!(kinds(&history(&app, &started).await, "ActivityStarted"), 1);
    }
}

// ----------------------------------------------------- slots and sessions

// An activity the old process left behind takes no slot of the new one: its
// session holds one activity at a time, and the new process gets the second.
// The leftover keeps its own lease but no longer renews the session.
#[tokio::test]
async fn a_left_over_session_activity_takes_no_slot_and_does_not_hold_the_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::register(&app, "worker", false, json!(["worker_sessions"])).await;
    let started = start(&app, "session").await;
    let task = old.poll("workflow", "w").await;
    let bound = json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),
        "worker_session":{"session_id":"one-slot","lease_seconds":90,"max_concurrent_activities":1}});
    let (status, done) = old.send("workflow", &task, "complete", completion(&task, json!([bound.clone(), bound]))).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let first = old.poll("activity", "first").await;
    assert_eq!(first["worker_session"]["session_id"], "one-slot", "{first}");
    assert!(old.poll("activity", "full").await.is_null(), "the session holds one activity");

    let new = Process::register(&app, "worker", false, json!(["worker_sessions"])).await;
    let shown = async || request(&app, "GET", "/api/worker-sessions/one-slot", Value::Null).await.1["session"].clone();
    assert_eq!(shown().await["status"], "orphaned");
    for route in ["heartbeat", "renew-lease", "status"] {
        let (status, answer) = old.send("activity", &first, route, json!({})).await;
        assert!(took(route, status, &answer), "{route}: {answer}");
        assert_eq!(shown().await["status"], "orphaned", "{route} doesn't take the session back");
    }

    let second = new.poll("activity", "second").await;
    assert_eq!((second["worker_session"]["session_id"].clone(), second["attempt_number"].clone()), (json!("one-slot"), json!(1)), "{second}");
    assert_ne!(second["activity_execution_id"], first["activity_execution_id"]);
    let session = shown().await;
    assert_eq!((session["status"].clone(), session["active_activity_count"].clone()), (json!("active"), json!(1)), "{session}");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    for process in [&old, &new] {
        let (status, answer) = process.send("activity", &first, "heartbeat", json!({})).await;
        assert!(took("heartbeat", status, &answer), "{answer}");
        assert_eq!(shown().await["lease_expires_at"], session["lease_expires_at"], "the leftover doesn't renew the session");
    }
    assert!(old.completes(&first).await);
    assert!(new.completes(&second).await);
    assert_eq!(kinds(&history(&app, &started).await, "ActivityCompleted"), 2);
}

// A completion that carries a workflow poll frees the worker's one slot for
// the workflow task. The leftover isn't in that slot, so the new process gets
// its task; the old process's result counts, but its poll is refused.
#[tokio::test]
async fn a_left_over_activity_neither_blocks_nor_makes_a_carried_poll() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::without_admission(&app).await;
    let (_, first) = old.begin("carried-old", retries(1)).await;
    let new = Process::without_admission(&app).await;
    let (own, second) = new.begin("carried-new", retries(1)).await;
    let carry = |id: &str| json!({"result":envelope(Payload::Null),
        "workflow_poll":{"worker_id":"worker","task_queue":"test","timeout_seconds":0,"poll_request_id":id}});
    let (status, done) = new.send("activity", &second, "complete", carry("carried-new")).await;
    assert_eq!((status, done["recorded"].clone(), done["workflow_poll"]["leased"].clone()), (StatusCode::OK, json!(true), json!(true)), "{done}");
    assert_eq!(done["workflow_poll"]["answer"]["task"]["workflow_id"], own["workflow_id"], "{done}");

    let (status, done) = old.send("activity", &first, "complete", carry("carried-old")).await;
    assert_eq!((status, done["recorded"].clone()), (StatusCode::OK, json!(true)), "{done}");
    assert_ne!(done["workflow_poll"]["leased"], true, "{done}");
    let resumed = new.poll("workflow", "resumed").await;
    assert_eq!(resumed["workflow_id"], "carried-old", "the new process takes it: {resumed}");
}

// A worker that lost a poll's answer in an outage registers again and repeats
// the poll: it gets the activity it was handed.
#[tokio::test]
async fn a_repeated_poll_after_registering_again_recovers_the_lost_answer() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::without_admission(&app).await;
    let (_, first) = old.schedule("lost-answer", json!({})).await;
    let new = Process::without_admission(&app).await;
    let again = new.poll("activity", "lost-answer-a").await;
    assert_eq!(again["activity_attempt_id"], first["activity_attempt_id"], "{again}");
    assert!(new.completes(&again).await);
}

// A standalone activity's host run has no workflow to handle the failure, so
// the policy alone decides whether it closes.
#[tokio::test]
async fn a_standalone_activity_survives_a_registration_and_follows_its_policy() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let old = Process::start(&app).await;
    let mut tasks = Vec::new();
    for (id, policy) in [("sa-done", retries(1)), ("sa-once", retries(1)), ("sa-twice", retries(2))] {
        let mut body = json!({"activity_id":id,"activity_type":"act","task_queue":"test"});
        if !policy.is_null() {
            body["retry_policy"] = policy;
        }
        let (status, started) = request(&app, "POST", "/api/activities", body).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let task = old.poll("activity", id).await;
        old.admit(&task).await;
        tasks.push(task);
    }
    let new = Process::start(&app).await;
    assert!(old.completes(&tasks[0]).await);
    leases_end(&database).await;
    for (id, status) in [("sa-done", "completed"), ("sa-once", "failed"), ("sa-twice", "running")] {
        let (_, shown) = request(&app, "GET", &format!("/api/activities/{id}"), Value::Null).await;
        assert_eq!(shown["status"], status, "{id}: {shown}");
    }
    let again = new.poll("activity", "again").await;
    assert_eq!(again["attempt_number"], 2, "{again}");
    assert!(new.poll("activity", "nothing-more").await.is_null());
}
