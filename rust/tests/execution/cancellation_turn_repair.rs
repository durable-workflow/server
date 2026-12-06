use super::{activity_cancellation_ack::deliver_at, concurrent_waits::stored_text, *};

#[tokio::test]
async fn scoped_repair_recovers_retained_activity_and_child_cancellation_releases() {
    for kind in ["activity", "child"] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap().with_workflow_turn_rollout();
        let app = router(runtime.clone());
        for (worker, queue, workflow_type) in [
            ("repair-parent", "test", "echo"),
            ("repair-child", "child-queue", "child"),
        ] {
            let (status, response) = request_protocol(&app, "POST", "/api/worker/register", json!({
                "worker_id":worker, "task_queue":queue, "runtime":"php",
                "supported_workflow_types":[workflow_type], "supported_activity_types":["stop-activity"],
                "capabilities":["cooperative_cancellation"],
                "capability_manifest":{
                    "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                    "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                    "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
                    "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
                },
            }), "1.20").await;
            assert_eq!(status, StatusCode::CREATED, "{response}");
        }
        let poll = async |worker: &str, queue: &str, task_kind: &str| {
            let version = if task_kind == "workflow" {
                "1.24"
            } else {
                "1.20"
            };
            let (status, body) = request_protocol(
                &app,
                "POST",
                &format!("/api/worker/{task_kind}-tasks/poll"),
                json!({"worker_id":worker, "task_queue":queue, "timeout_seconds":0}),
                version,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["task"].clone()
        };
        let finish = async |task: &Value, commands: Value| {
            let path = format!(
                "/api/worker/workflow-tasks/{}/complete",
                task["task_id"].as_str().unwrap()
            );
            let (status, body) =
                request_protocol(&app, "POST", &path, completion(task, commands), "1.24").await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        let start = start(&app, "retained-cancellation-release").await;
        let run = start["run_id"].as_str().unwrap();
        let initial = poll("repair-parent", "test", "workflow").await;
        let waiting = if kind == "activity" {
            json!({"type":"schedule_activity", "activity_type":"stop-activity",
                "arguments":envelope(Payload::Array(vec![])), "start_to_close_timeout":300,
                "cancellation_policy":"wait_cancellation_completed"})
        } else {
            let mut child = child_command(1);
            child["queue"] = json!("child-queue");
            child["parent_close_policy"] = json!("request_cancellation");
            child["cancellation_policy"] = json!("wait_cancellation_completed");
            child
        };
        finish(&initial, json!([waiting])).await;
        let activity = if kind == "activity" {
            Some(poll("repair-parent", "test", "activity").await)
        } else {
            let child = poll("repair-child", "child-queue", "workflow").await;
            finish(&child, json!([{"type":"start_timer","delay_seconds":600}])).await;
            None
        };
        let (status, cancellation) = request(
            &app,
            "POST",
            "/api/workflows/retained-cancellation-release/request-cancellation",
            json!({"reason":"stop retained wait","cleanup_timeout_seconds":120}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{cancellation}");
        let request_id = &cancellation["cancellation_request"]["request_id"];
        let writer = poll("repair-parent", "test", "workflow").await;
        assert_eq!(writer["workflow_task_turn"]["turn_sequence"], 2);
        let (status, held) = deliver_at(&app, &writer, request_id, 1, kind).await;
        assert_eq!(status, StatusCode::OK, "{held}");
        assert_eq!(held["claim_released"], true, "{held}");
        let history = run_history(&app, &start["workflow_id"], &start["run_id"]).await;
        let cut = history.as_array().unwrap().last().unwrap()["sequence"]
            .as_i64()
            .unwrap();
        // Recreate the 3.41.0 turn row even on source that closes new releases.
        let writer_id = writer["task_id"].as_str().unwrap();
        database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE dw_workflow_turns SET history_end_sequence=NULL,open_guard=1,writing_task_id='{writer_id}' WHERE workflow_run_id='{run}' AND turn_sequence=2"
        ))).await;
        assert!(poll("repair-parent", "test", "workflow").await.is_null());

        if let Some(activity) = activity {
            let path = format!(
                "/api/worker/activity-tasks/{}/acknowledge-cancellation",
                activity["task_id"].as_str().unwrap()
            );
            let (status, ack) = request_protocol(&app, "POST", &path, json!({
                "lease_owner":activity["lease_owner"], "activity_attempt_id":activity["activity_attempt_id"],
                "request_id":request_id,
            }), "1.20").await;
            assert_eq!(status, StatusCode::OK, "{ack}");
            assert_eq!(ack["acknowledged"], true, "{ack}");
        } else {
            let child = poll("repair-child", "child-queue", "workflow").await;
            let (status, delivered) = deliver_at(
                &app,
                &child,
                &child["cancellation_request"]["request_id"],
                1,
                "timer",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{delivered}");
            assert_eq!(delivered["delivered"], true, "{delivered}");
            finish(
                &child,
                json!([{"type":"complete_workflow", "result":envelope(Payload::Null)}]),
            )
            .await;
        }

        let successor_id = stored_text(&database, &format!(
            "SELECT id FROM workflow_tasks WHERE workflow_run_id='{run}' AND status='ready' AND task_type='workflow'"
        )).await.unwrap();
        assert!(poll("repair-parent", "test", "workflow").await.is_null());
        let path = format!("/api/workflows/retained-cancellation-release/runs/{run}/repair");
        database
            .execute(sqlx::AssertSqlSafe(format!(
                "UPDATE workflow_tasks SET attempt_count=1 WHERE id='{successor_id}'"
            )))
            .await;
        let (status, refusal) = request(&app, "POST", &path, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{refusal}");
        assert_eq!(refusal["outcome"], "repair_not_needed", "{refusal}");
        assert!(poll("repair-parent", "test", "workflow").await.is_null());
        database
            .execute(sqlx::AssertSqlSafe(format!(
                "UPDATE workflow_tasks SET attempt_count=0 WHERE id='{successor_id}'"
            )))
            .await;
        let (status, repaired) = request(&app, "POST", &path, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{repaired}");
        assert_eq!(repaired["outcome"], "repair_dispatched", "{repaired}");

        let successor = poll("repair-parent", "test", "workflow").await;
        assert_eq!(successor["task_id"], successor_id, "{successor}");
        assert_eq!(
            successor["workflow_task_turn"]["turn_sequence"], 3,
            "{successor}"
        );
        let (status, delivered) = deliver_at(&app, &successor, request_id, 1, kind).await;
        assert_eq!(status, StatusCode::OK, "{delivered}");
        assert_eq!(delivered["delivered"], true, "{delivered}");
        finish(
            &successor,
            json!([
                {"type":"record_side_effect", "result":envelope(Payload::Long(7))},
                {"type":"complete_workflow", "result":envelope(Payload::Null)},
            ]),
        )
        .await;
        assert!(poll("repair-parent", "test", "workflow").await.is_null());

        let path = format!(
            "/api/workflows/retained-cancellation-release/runs/{run}/history/export?schema_version=3"
        );
        let (status, exported) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{exported}");
        assert_eq!(exported["schema_version"], 3);
        let turns = exported["workflow_task_turns"].as_array().unwrap();
        assert_eq!(turns.len(), 3, "{turns:?}");
        assert_eq!(turns[1]["history_end_sequence"], cut, "{turns:?}");
        assert!(
            turns
                .iter()
                .all(|turn| turn["history_end_sequence"].is_number()),
            "{turns:?}"
        );
        let history = exported["history_events"].as_array().unwrap();
        for event in [
            "CooperativeCancellationDelivered",
            "SideEffectRecorded",
            "WorkflowCancelled",
        ] {
            assert_eq!(
                history.iter().filter(|row| row["type"] == event).count(),
                1,
                "{history:?}"
            );
        }
        assert_eq!(
            history.last().unwrap()["payload"]["cancellation_cleanup"]["outcome"],
            "completed"
        );
        runtime.close().await;
        database.remove().await;
    }
}
