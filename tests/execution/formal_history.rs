//! Server #1958: replays the Lean model's history monotonicity and claim-cut
//! fencing scenarios (`formal/vectors/history-v1.json`) over HTTP on every
//! supported database. Holds the Server to strictly contiguous `1..=N` history
//! sequences, at-most-one terminal event, #1875 signal-behind-selection fencing,
//! and #1811 update-behind-wake fencing.
use super::selections::child_and_signal_selection;
use super::*;

#[derive(serde::Deserialize)]
struct Vectors {
    fixture_schema: String,
    scenarios: Vec<Scenario>,
}

#[derive(serde::Deserialize)]
struct Scenario {
    id: String,
    steps: Vec<Value>,
}

fn assert_history_invariants(history: &Value, context: &str, allow_abandoned_post_cancel: bool) {
    let events = history.as_array().expect("history array");
    assert!(!events.is_empty(), "{context}: empty history");
    let mut terminal_idx: Option<(usize, &str)> = None;
    for (idx, ev) in events.iter().enumerate() {
        let expected_seq = (idx + 1) as i64;
        assert_eq!(
            ev["sequence"].as_i64(),
            Some(expected_seq),
            "{context}: non-contiguous history sequence at index {idx}: {history}"
        );
        let et = ev["event_type"].as_str().unwrap_or("");
        if matches!(
            et,
            "WorkflowCompleted"
                | "WorkflowFailed"
                | "WorkflowCancelled"
                | "WorkflowTerminated"
                | "WorkflowContinuedAsNew"
                | "WorkflowTimedOut"
        ) {
            assert!(
                terminal_idx.is_none(),
                "{context}: duplicate terminal event {et}: {history}"
            );
            terminal_idx = Some((idx, et));
        } else if let Some((_, term)) = terminal_idx {
            let allowed = allow_abandoned_post_cancel
                && term == "WorkflowCancelled"
                && matches!(
                    et,
                    "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ActivityCancelled"
                );
            assert!(
                allowed,
                "{context}: unexpected event {et} after terminal {term}: {history}"
            );
        }
    }
}

async fn replay_scenario(database: &TestDatabase, scenario: &Scenario) {
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let wf_id = format!("formal-history-{}", scenario.id);
    let parent_worker = "fh-parent";
    let child_worker = "fh-child";
    if scenario.id.contains("update") {
        update_worker(&app, parent_worker).await;
    } else if scenario.id.contains("cooperatively-cancelled") {
        let (st, reg) = request_protocol(
            &app,
            "POST",
            "/api/worker/register",
            json!({
                "worker_id": parent_worker,
                "task_queue": "test",
                "runtime": "rust",
                "supported_workflow_types": ["echo"],
                "supported_activity_types": ["act"],
                "capabilities": ["cooperative_cancellation"]
            }),
            "1.20",
        )
        .await;
        assert!(st.is_success(), "register {parent_worker}: {reg}");
    } else {
        register(&app, parent_worker, json!(["echo"]), json!(["act"])).await;
    }
    register(&app, child_worker, json!(["selection-child"]), json!([])).await;

    let started = start(&app, &wf_id).await;
    let run_id = started["run_id"].as_str().unwrap().to_owned();
    let mut initial_task = if scenario.id.contains("cooperatively-cancelled") {
        let (st, polled) = request_protocol(
            &app,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({"worker_id": parent_worker, "task_queue": "test", "timeout_seconds": 0}),
            "1.20",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{polled}");
        Some(polled["task"].clone())
    } else {
        Some(poll(&app, parent_worker, "workflow").await)
    };
    let mut child_task: Option<Value> = None;
    let mut signal_claim: Option<Value> = None;
    let mut update_claim: Option<Value> = None;
    let mut update_id: Option<Value> = None;
    let mut activity_task: Option<Value> = None;
    let mut timer_active = false;
    let mut allow_abandoned = false;

    for (idx, step) in scenario.steps.iter().enumerate() {
        let op = step["op"].as_str().unwrap();
        let expect = step["expect"].as_str().unwrap();
        let ctx = format!("{} step {idx} ({op})", scenario.id);

        match op {
            "open_selection" => {
                if let Some(task) = initial_task.take() {
                    let (status, body) = finish_task(&app, &task, child_and_signal_selection()).await;
                    assert_eq!(expect, "appended", "{ctx}: {body}");
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                    child_task = Some(poll(&app, child_worker, "workflow").await);
                } else {
                    // Run is already closed; starting another selection command is impossible.
                    assert_eq!(expect, "refused", "{ctx}");
                }
            }
            "receive_signal" => {
                let (status, body) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf_id}/signal/first"),
                    json!({"input": envelope(Payload::Array(vec![Payload::Long(1)]))}),
                )
                .await;
                if expect == "appended" {
                    assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {body}");
                } else {
                    assert!(
                        !status.is_success() || body["outcome"] == "rejected_not_active",
                        "{ctx}: expected refusal, got {status} {body}"
                    );
                }
            }
            "claim_signal" => {
                let task = poll(&app, parent_worker, "workflow").await;
                if expect == "claimed" {
                    assert!(task.is_object(), "{ctx}: expected signal claim");
                    signal_claim = Some(task);
                } else {
                    assert!(!task.is_object(), "{ctx}: expected no claim, got {task}");
                }
            }
            "claim_update" => {
                if let Some(task) = initial_task.take() {
                    let (status, body) =
                        finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                    timer_active = true;
                }
                if update_id.is_none() {
                    let (status, accepted) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{wf_id}/update/set"),
                        json!({
                            "input": envelope(Payload::Array(vec![Payload::Long(5)])),
                            "wait_for": "accepted"
                        }),
                    )
                    .await;
                    if expect == "refused" {
                        assert!(
                            !status.is_success() || accepted["outcome"] == "rejected_not_active",
                            "{ctx}: expected closed update refusal, got {status} {accepted}"
                        );
                        continue;
                    }
                    assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {accepted}");
                    update_id = Some(accepted["update_id"].clone());
                } else if expect == "claimed" {
                    // Drain any resumed timer task first, as Server #1811 requires.
                    let maybe = poll(&app, parent_worker, "workflow").await;
                    if maybe["resume_source_kind"] == "timer" {
                        let (status, body) = finish_task(
                            &app,
                            &maybe,
                            json!([{"type":"open_signal_wait","signal_name":"finish"}]),
                        )
                        .await;
                        assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                    } else if maybe.is_object() {
                        update_claim = Some(maybe);
                    }
                }
                if update_claim.is_none() {
                    let task = poll(&app, parent_worker, "workflow").await;
                    if expect == "claimed" {
                        assert!(task.is_object(), "{ctx}: expected update claim");
                        update_claim = Some(task);
                    } else {
                        assert!(!task.is_object(), "{ctx}: expected refused update claim, got {task}");
                    }
                }
            }
            "resolve_selection" => {
                let child = child_task.take().expect("child task");
                let (status, body) = finish_task(
                    &app,
                    &child,
                    json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]),
                )
                .await;
                if expect == "appended" {
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                    let hist = run_history(&app, &json!(wf_id), &json!(run_id)).await;
                    let resolved = hist
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|e| e["event_type"] == "SelectionResolved")
                        .count();
                    assert_eq!(resolved, 1, "{ctx}: expected 1 SelectionResolved: {hist}");
                } else {
                    // Signal already won the selection; child may still complete as a child run,
                    // while parent's SelectionResolved remains uniquely the signal winner.
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                    let hist = run_history(&app, &json!(wf_id), &json!(run_id)).await;
                    let winners: Vec<_> = hist
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|e| e["event_type"] == "SelectionResolved")
                        .collect();
                    assert_eq!(winners.len(), 1, "{ctx}: selection must keep single winner: {hist}");
                    assert_eq!(winners[0]["payload"]["operation_kind"], "signal", "{ctx}: {hist}");
                }
            }
            "resolve_wait" => {
                if !timer_active {
                    assert_eq!(expect, "refused", "{ctx}");
                    continue;
                }
                database
                    .execute(sqlx::AssertSqlSafe(format!(
                        "UPDATE workflow_run_timers SET fire_at='2000-01-01 00:00:00' WHERE workflow_run_id='{run_id}' AND status='pending'"
                    )))
                    .await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let hist = run_history(&app, &json!(wf_id), &json!(run_id)).await;
                        if hist
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|e| e["event_type"] == "TimerFired")
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{ctx}: timer did not fire"));
                assert_eq!(expect, "appended", "{ctx}");
            }
            "complete_signal_claim" => {
                let claim = signal_claim.take().expect("signal claim");
                let (status, body) = finish_task(
                    &app,
                    &claim,
                    json!([{"type":"open_signal_wait","signal_name":"after"}]),
                )
                .await;
                if expect == "fenced_selection_behind_cut" {
                    assert_eq!(status, StatusCode::CONFLICT, "{ctx}: {body}");
                    assert_eq!(body["reason"], "signal_queued_behind_selection", "{ctx}: {body}");
                    assert_eq!(body["recorded"], false, "{ctx}: {body}");
                    assert_eq!(body["task_status"], "ready", "{ctx}: {body}");
                } else {
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                }
            }
            "complete_update_claim" => {
                let claim = update_claim.take().expect("update claim");
                let uid = update_id.as_ref().expect("update id");
                let (status, body) = finish_task(
                    &app,
                    &claim,
                    json!([{"type":"complete_update","update_id":uid,"result":envelope(Payload::Long(5))}]),
                )
                .await;
                if expect == "fenced_update_behind_wake" {
                    assert_eq!(status, StatusCode::CONFLICT, "{ctx}: {body}");
                    assert_eq!(body["reason"], "update_queued_behind_wake", "{ctx}: {body}");
                    assert_eq!(body["recorded"], false, "{ctx}: {body}");
                    assert_eq!(body["task_status"], "ready", "{ctx}: {body}");
                } else {
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                }
            }
            "close_run" => {
                let reason = step["reason"].as_str().unwrap();
                if expect == "refused" {
                    let (status, body) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{wf_id}/terminate"),
                        json!({"reason":"late terminate"}),
                    )
                    .await;
                    assert!(!status.is_success(), "{ctx}: expected refusal on closed run, got {status} {body}");
                } else if reason == "cooperatively_cancelled" {
                    allow_abandoned = true;
                    // Schedule an abandon-policy activity before cooperative cancellation.
                    let task = initial_task.take().expect("initial task");
                    let (status, body) = request_protocol(
                        &app,
                        "POST",
                        &format!(
                            "/api/worker/workflow-tasks/{}/complete",
                            task["task_id"].as_str().unwrap()
                        ),
                        json!({
                            "lease_owner": task["lease_owner"],
                            "workflow_task_attempt": task["workflow_task_attempt"],
                            "commands": [{
                                "type": "schedule_activity",
                                "activity_type": "act",
                                "task_queue": "test",
                                "cancellation_policy": "abandon",
                                "schedule_to_close_timeout": 300,
                                "arguments": envelope(Payload::Array(vec![]))
                            }]
                        }),
                        "1.20",
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                    activity_task = Some(poll(&app, parent_worker, "activity").await);
                    let (status, req) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{wf_id}/request-cancellation"),
                        json!({"reason":"formal history","cleanup_timeout_seconds":60}),
                    )
                    .await;
                    assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {req}");
                    let request_id = req["cancellation_request"]["request_id"].clone();
                    let (status, polled) = request_protocol(
                        &app,
                        "POST",
                        "/api/worker/workflow-tasks/poll",
                        json!({"worker_id": parent_worker, "task_queue": "test", "timeout_seconds": 0}),
                        "1.20",
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {polled}");
                    let cancel_task = polled["task"].clone();
                    assert!(cancel_task.is_object(), "{ctx}: expected cancel workflow task");
                    let (status, delivered) = request_protocol(
                        &app,
                        "POST",
                        &format!(
                            "/api/worker/workflow-tasks/{}/deliver-cancellation",
                            cancel_task["task_id"].as_str().unwrap()
                        ),
                        json!({
                            "lease_owner": cancel_task["lease_owner"],
                            "workflow_task_attempt": cancel_task["workflow_task_attempt"],
                            "request_id": request_id,
                            "sequence": 1,
                            "call_kind": "activity"
                        }),
                        "1.20",
                    )
                    .await;
                    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{ctx}: {delivered}");
                    let (status, closed) = finish_task(
                        &app,
                        &cancel_task,
                        json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {closed}");
                } else {
                    let (status, body) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{wf_id}/terminate"),
                        json!({"reason":"formal history close"}),
                    )
                    .await;
                    assert!(status.is_success(), "{ctx}: {body}");
                    initial_task = None;
                }
            }
            "settle_abandoned_activity" => {
                if expect == "refused" {
                    assert!(activity_task.is_none(), "{ctx}: no abandoned activity in direct-close scenario");
                } else {
                    let act = activity_task.take().expect("abandoned activity task");
                    let (status, body) = request(
                        &app,
                        "POST",
                        &format!("/api/worker/activity-tasks/{}/complete", act["task_id"].as_str().unwrap()),
                        json!({
                            "lease_owner": parent_worker,
                            "activity_attempt_id": act["activity_attempt_id"],
                            "result": envelope(Payload::Null)
                        }),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                }
            }
            other => panic!("{ctx}: unknown history vector op {other}"),
        }

        let hist = run_history(&app, &json!(wf_id), &json!(run_id)).await;
        assert_history_invariants(&hist, &ctx, allow_abandoned);
    }

    runtime.close().await;
}

#[tokio::test]
async fn history_monotonicity_and_claim_cut_vectors_hold_on_server() {
    let vectors: Vectors =
        serde_json::from_str(include_str!("../../formal/vectors/history-v1.json")).unwrap();
    assert_eq!(vectors.fixture_schema, "durable-workflow.formal-history/v1");
    assert!(!vectors.scenarios.is_empty());

    let database = TestDatabase::new().await;
    for scenario in &vectors.scenarios {
        replay_scenario(&database, scenario).await;
    }
    database.remove().await;
}
