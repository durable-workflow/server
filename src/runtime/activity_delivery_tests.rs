//! Exercise the same delivery fences against independent Native stores.

use super::cancellation::TerminalCommand;
use super::store::{Store, now};
use super::{QueryTaskConfig, activity_deadlines::Enforcement, activity_deliveries::CAPABILITY};
use crate::codec::{Value as Payload, ValueCodec};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Semaphore;

struct Case {
    name: String,
    run_id: String,
    task: Value,
    fence: Value,
}

impl Case {
    fn task_id(&self) -> &str {
        self.task["task_id"].as_str().unwrap()
    }

    fn token(&self) -> &str {
        self.fence["registration_token"].as_str().unwrap()
    }
}

fn input() -> Value {
    json!({"codec":"avro", "blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()})
}

fn poll(worker: &str, queue: &str, request: &str) -> Value {
    json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0,"poll_request_id":format!("{queue}-{request}")})
}

fn no_carried_poll() -> super::carried_polls::Config<'static> {
    super::carried_polls::Config {
        protocol: None,
        pages: Default::default(),
        default_wait: 30,
    }
}

fn fence(task: &Value, registration: &Value) -> Value {
    json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":task["lease_owner"],
        "registration_token":registration["registration_token"]})
}

store_methods! {
    async fn register_delivery_test_worker(&self, worker: &str, queue: &str, enabled: bool) -> Value {
        let capabilities = if enabled { json!([CAPABILITY]) } else { json!([]) };
        self.register(json!({"worker_id":worker,"task_queue":queue,"runtime":"rust",
            "supported_workflow_types":["delivery"],"supported_activity_types":["delivery"],
            "capabilities":capabilities}), &QueryTaskConfig::default()).await.unwrap()
    }

    async fn delivery_test_workflow(&self, name: &str, task: &Value, command: Value) {
        let body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "commands":[command]});
        let result = self.complete_or_checkpoint(task["task_id"].as_str().unwrap(), body,
            Arc::new(Semaphore::new(1)), Default::default(), None, no_carried_poll(), Default::default(), None)
            .await.unwrap_or_else(|error| panic!("workflow {name}: {error:?}"));
        assert_eq!(result["recorded"], true);
    }

    async fn delivery_test_case(&self, name: &str) -> Case {
        let registration = self.register_delivery_test_worker("original", name, true).await;
        let result = self.start(json!({"workflow_id":name,"workflow_type":"delivery","task_queue":name,"input":input()}),
            BTreeMap::new(), None, None).await.unwrap();
        let run_id = result["run_id"].as_str().unwrap().to_owned();
        let workflow = self.poll(poll("original", name, "opening"), "workflow", "1.20").await.unwrap()["task"].clone();
        self.delivery_test_workflow(name, &workflow,
            json!({"type":"schedule_activity","activity_type":"delivery","arguments":input(),
                "schedule_to_start_timeout":1200,"schedule_to_close_timeout":1800,
                "start_to_close_timeout":900,"heartbeat_timeout":600})).await;
        let claim = self.poll(poll("original", name, "first-delivery"), "activity", "1.20").await.unwrap();
        let task = claim["task"].clone();
        assert_eq!(task["admission_required"], true);
        assert_eq!(task["attempt_number"], 1);
        assert_eq!(task["run_id"], run_id);
        let deadlines = &task["deadlines"];
        assert!(deadlines["schedule_to_start"].is_string());
        assert!(deadlines["schedule_to_close"].is_string());
        assert!(deadlines.get("start_to_close").is_none());
        assert!(deadlines.get("heartbeat").is_none());
        let proof = fence(&task, &registration);
        let case = Case { name:name.to_owned(), run_id, task, fence:proof };
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);
        case
    }

    async fn delivery_test_event_count(&self, case: &Case, kind: &str) -> i64 {
        Self::scalar("SELECT COUNT(*) FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type=$2")
            .bind(&case.run_id).bind(kind).fetch_one(&self.pool).await.unwrap()
    }

    async fn delivery_test_state(&self, case: &Case) -> (String, i64) {
        let row = Self::query("SELECT status,attempt_count FROM workflow_tasks WHERE id=$1")
            .bind(case.task_id()).fetch_one(&self.pool).await.unwrap();
        (DB::string(&row, "status").unwrap(), DB::number(&row, "attempt_count").unwrap())
    }

    async fn qualify_activity_release_history(&self, other: &Self) {
        let case = self.delivery_test_case("release-history").await;
        let old = self.poll(poll("original", &case.name, "first-delivery"), "activity", "1.20").await.unwrap();
        assert_eq!(old["task"], case.task);
        assert!(self.heartbeat_activity(case.task_id(), json!({
            "lease_owner":"original","activity_attempt_id":case.task["activity_attempt_id"]
        })).await.is_err());
        assert!(self.complete_activity(case.task_id(), json!({
            "lease_owner":"original","activity_attempt_id":case.task["activity_attempt_id"],"result":input()
        }), None, no_carried_poll()).await.is_err());
        assert_eq!(self.delivery_test_state(&case).await, ("leased".to_owned(), 0));

        let receipt = self.release_activity_delivery(case.task_id(), case.fence.clone()).await.unwrap();
        assert_eq!(receipt["outcome"], "released");
        assert_eq!(self.delivery_test_state(&case).await, ("ready".to_owned(), 0));
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);

        let replacement = other.register_delivery_test_worker("original", &case.name, true).await;
        let task = other.poll(poll("original", &case.name, "replacement"), "activity", "1.20").await.unwrap()["task"].clone();
        assert_eq!(task["task_id"], case.task["task_id"]);
        assert_eq!(task["activity_execution_id"], case.task["activity_execution_id"]);
        assert_eq!(task["attempt_number"], 1);
        assert_eq!(task["deadlines"], case.task["deadlines"]);
        assert_ne!(task["activity_attempt_id"], case.task["activity_attempt_id"]);
        assert!(self.admit_activity_delivery(case.task_id(), case.fence.clone()).await.is_err());
        let mut wrong = case.fence.clone();
        wrong["registration_token"] = replacement["registration_token"].clone();
        assert!(self.release_activity_delivery(case.task_id(), wrong).await.is_err());
        assert_eq!(other.release_activity_delivery(case.task_id(), case.fence.clone()).await.unwrap(), receipt);
        assert!(other.poll(poll("original", &case.name, "first-delivery"), "activity", "1.20").await.is_err());

        let body = fence(&task, &replacement);
        let admitted = other.admit_activity_delivery(case.task_id(), body.clone()).await.unwrap();
        assert_eq!(admitted["outcome"], "admitted");
        assert_eq!(admitted["attempt_number"], 1);
        for key in ["schedule_to_start", "schedule_to_close"] {
            assert_eq!(admitted["deadlines"][key], case.task["deadlines"][key]);
        }
        assert!(admitted["deadlines"]["start_to_close"].is_string());
        assert!(admitted["deadlines"]["heartbeat"].is_string());
        assert_eq!(self.admit_activity_delivery(case.task_id(), body.clone()).await.unwrap(), admitted);
        assert!(self.release_activity_delivery(case.task_id(), body.clone()).await.is_err());
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 1);
        let result = self.heartbeat_activity(case.task_id(), json!({
            "lease_owner":"original","activity_attempt_id":task["activity_attempt_id"],"message":"running"
        })).await.unwrap();
        assert_eq!(result["heartbeat_recorded"], true);
        assert!(self.release_activity_delivery(case.task_id(), body.clone()).await.is_err());
        let result = other.complete_activity(case.task_id(), json!({
            "lease_owner":"original","activity_attempt_id":task["activity_attempt_id"],"result":input()
        }), None, no_carried_poll()).await.unwrap();
        assert_eq!(result["recorded"], true);
        assert!(self.release_activity_delivery(case.task_id(), body).await.is_err());
        let workflow = self.poll(poll("original", &case.name, "resume"), "workflow", "1.20").await.unwrap()["task"].clone();
        assert_eq!(workflow["run_id"], case.run_id);
        self.delivery_test_workflow(&case.name, &workflow, json!({"type":"complete_workflow","result":input()})).await;
        for (kind, expected) in [("ActivityStarted",1),("ActivityCompleted",1),("ActivityRetryScheduled",0),
                                 ("ActivityFailed",0),("WorkflowCompleted",1)] {
            assert_eq!(self.delivery_test_event_count(&case, kind).await, expected, "{kind}");
        }
    }

    async fn qualify_activity_delivery_races(&self, other: &Self) {
        let case = self.delivery_test_case("admit-race").await;
        let (admit, release) = tokio::join!(
            self.admit_activity_delivery(case.task_id(), case.fence.clone()),
            other.release_activity_delivery(case.task_id(), case.fence.clone()),
        );
        assert_ne!(admit.is_ok(), release.is_ok());
        let count = i64::from(admit.is_ok());
        let status = if admit.is_ok() { "leased" } else { "ready" };
        assert_eq!(self.delivery_test_state(&case).await, (status.to_owned(), count));
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, count);

        let case = self.delivery_test_case("expiry-race").await;
        Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
            .bind(DB::bind_time(now() - chrono::Duration::seconds(1))).bind(case.task_id())
            .execute(&self.pool).await.unwrap();
        let (expiry, release) = tokio::join!(self.enforce_lease_expiry(case.task_id()),
            other.release_activity_delivery(case.task_id(), case.fence.clone()));
        assert!(matches!(expiry.unwrap(),Enforcement::Enforced { retried:false }));
        assert!(release.is_err());
        assert_eq!(self.delivery_test_state(&case).await, ("ready".to_owned(), 0));

        let case = self.delivery_test_case("cancel-race").await;
        let (cancel, release) = tokio::join!(
            self.close_workflow(TerminalCommand::Terminate, &case.name, Some(&case.run_id), None, None, None),
            other.release_activity_delivery(case.task_id(), case.fence.clone()),
        );
        assert!(cancel.is_ok());
        assert!(release.is_err() || release.unwrap()["outcome"] == "released");
        assert_ne!(self.delivery_test_state(&case).await.0, "ready");
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);

        let case = self.delivery_test_case("deregister-race").await;
        let (deregister, release) = tokio::join!(
            self.deregister_fenced("original", json!({"registration_token":case.token()}), Arc::new(Semaphore::new(1))),
            other.release_activity_delivery(case.task_id(), case.fence.clone()),
        );
        assert_eq!(deregister.unwrap()["outcome"], "deregistered");
        assert!(release.is_err() || release.unwrap()["outcome"] == "released");
        assert_eq!(self.delivery_test_state(&case).await, ("ready".to_owned(), 0));
        assert_eq!(self.delivery_test_event_count(&case, "ActivityFailed").await, 0);

        let case = self.delivery_test_case("legacy-deregistration").await;
        self.remove_worker("original").await.unwrap();
        assert_eq!(self.delivery_test_state(&case).await, ("leased".to_owned(), 0));
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);
    }

    async fn qualify_legacy_replacement(&self, other: &Self) {
        let case = self.delivery_test_case("legacy-replacement").await;
        other.register_delivery_test_worker("original", &case.name, false).await;
        let request = poll("original", &case.name, "legacy-delivery");
        let task = other.poll(request.clone(), "activity", "1.20").await.unwrap()["task"].clone();
        assert_eq!(task["task_id"], case.task["task_id"]);
        assert_ne!(task["activity_attempt_id"], case.task["activity_attempt_id"]);
        assert_eq!(task["attempt_number"], 1);
        assert!(task.get("admission_required").is_none());
        assert_eq!(self.poll(request, "activity", "1.20").await.unwrap()["task"], task);
        assert!(self.admit_activity_delivery(case.task_id(), case.fence.clone()).await.is_err());
        assert!(self.release_activity_delivery(case.task_id(), case.fence.clone()).await.is_err());
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 1);

        self.remove_worker("original").await.unwrap();
        assert_eq!(self.delivery_test_event_count(&case, "ActivityRetryScheduled").await, 1);
    }

    async fn qualify_reservation_lease_expiry(&self, other: &Self) {
        let parse_expiry = |value: &Value| {
            chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap())
                .unwrap()
                .to_utc()
        };

        // Case 1: reserved activity gets a ~30s reservation lease (not 300s),
        // expires after 31s without consuming an attempt, transfers to an idle
        // second worker as attempt 1, and grants the full 300s lease on admit.
        let case = self.delivery_test_case("reservation-lease").await;
        let reserved_expires = parse_expiry(&case.task["lease_expires_at"]);
        let reserved_left = (reserved_expires - now()).num_seconds();
        assert!(
            (20..=31).contains(&reserved_left),
            "Server #2238: reservation lease should be ~30s, got {reserved_left}s ({})",
            case.task["lease_expires_at"]
        );

        // Shift the stored lease back by 31 seconds to simulate 31s elapsing.
        let after_31s = reserved_expires - chrono::Duration::seconds(31);
        Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
            .bind(DB::bind_time(after_31s))
            .bind(case.task_id())
            .execute(&self.pool)
            .await
            .unwrap();
        // A late confirmation arriving after the reservation ended is refused
        // even before the lease-expiry sweep runs, and nothing starts.
        assert!(
            self.admit_activity_delivery(case.task_id(), case.fence.clone())
                .await
                .is_err(),
            "late admit after reservation expiry must be refused"
        );
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);

        // Sweep returns the expired reservation to ready without consuming an attempt.
        assert!(matches!(
            other.enforce_lease_expiry(case.task_id()).await.unwrap(),
            Enforcement::Enforced { retried: false }
        ));
        assert_eq!(self.delivery_test_state(&case).await, ("ready".to_owned(), 0));
        assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);

        // Idle second worker takes over as attempt 1.
        let backup = other.register_delivery_test_worker("backup", &case.name, true).await;
        let takeover = other
            .poll(poll("backup", &case.name, "takeover"), "activity", "1.20")
            .await
            .unwrap()["task"]
            .clone();
        assert_eq!(takeover["task_id"], case.task["task_id"]);
        assert_eq!(takeover["attempt_number"], 1);
        assert_eq!(takeover["admission_required"], true);
        let takeover_left = (parse_expiry(&takeover["lease_expires_at"]) - now()).num_seconds();
        assert!(
            (20..=31).contains(&takeover_left),
            "takeover reservation lease should be ~30s, got {takeover_left}s"
        );

        // Late admit from the original worker is still refused after takeover.
        assert!(
            self.admit_activity_delivery(case.task_id(), case.fence.clone())
                .await
                .is_err()
        );

        // Backup confirms in time and receives the ordinary 300s activity lease.
        let admitted = other
            .admit_activity_delivery(case.task_id(), fence(&takeover, &backup))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted");
        assert_eq!(admitted["attempt_number"], 1);
        let admitted_expires = parse_expiry(&admitted["lease_expires_at"]);
        let admitted_left = (admitted_expires - now()).num_seconds();
        assert!(
            (285..=305).contains(&admitted_left),
            "admitted activity must get the ordinary 300s lease, got {admitted_left}s"
        );
        let row = Self::query("SELECT lease_expires_at FROM workflow_tasks WHERE id=$1")
            .bind(case.task_id())
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let stored_left = (DB::instant(&row, "lease_expires_at").unwrap() - now()).num_seconds();
        assert!(
            (285..=305).contains(&stored_left),
            "stored task lease must be ~300s after admit, got {stored_left}s"
        );

        // Complete the activity and workflow; it must have run exactly once.
        let done = other
            .complete_activity(
                case.task_id(),
                json!({"lease_owner":"backup","activity_attempt_id":takeover["activity_attempt_id"],"result":input()}),
                None,
                no_carried_poll(),
            )
            .await
            .unwrap();
        assert_eq!(done["recorded"], true);
        let workflow = self
            .poll(poll("backup", &case.name, "resume"), "workflow", "1.20")
            .await
            .unwrap()["task"]
            .clone();
        self.delivery_test_workflow(&case.name, &workflow, json!({"type":"complete_workflow","result":input()}))
            .await;
        for (kind, expected) in [
            ("ActivityStarted", 1),
            ("ActivityCompleted", 1),
            ("ActivityRetryScheduled", 0),
            ("ActivityFailed", 0),
            ("WorkflowCompleted", 1),
        ] {
            assert_eq!(self.delivery_test_event_count(&case, kind).await, expected, "{kind}");
        }
    }

    async fn qualify_reregistration_returns_reservation(&self, other: &Self) {
        // Server #2201: when a worker ID is registered again right as an old
        // process receives a reservation, refusing the old process's admit or
        // release returns the unadmitted reservation to the queue in the same
        // request instead of waiting for the lease to expire.
        for action in ["admit", "release"] {
            let name = format!("reregister-{action}");
            let old = self.register_delivery_test_worker("original", &name, true).await;
            let result = self
                .start(
                    json!({"workflow_id":name,"workflow_type":"delivery","task_queue":name,"input":input()}),
                    BTreeMap::new(),
                    None,
                    None,
                )
                .await
                .unwrap();
            let run_id = result["run_id"].as_str().unwrap().to_owned();
            let workflow = self
                .poll(poll("original", &name, "opening"), "workflow", "1.20")
                .await
                .unwrap()["task"]
                .clone();
            self.delivery_test_workflow(
                &name,
                &workflow,
                json!({"type":"schedule_activity","activity_type":"delivery","arguments":input(),
                    "schedule_to_start_timeout":1200,"schedule_to_close_timeout":1800,
                    "start_to_close_timeout":900,"heartbeat_timeout":600}),
            )
            .await;

            // A second process registers the same worker ID before the old
            // process's open poll claims the activity.
            let replacement = other.register_delivery_test_worker("original", &name, true).await;
            let stray = self
                .poll(poll("original", &name, "stray"), "activity", "1.20")
                .await
                .unwrap()["task"]
                .clone();
            assert_eq!(stray["admission_required"], true);
            assert_eq!(stray["attempt_number"], 1);
            let case = Case {
                name: name.clone(),
                run_id,
                task: stray.clone(),
                fence: fence(&stray, &old),
            };
            assert_eq!(self.delivery_test_state(&case).await, ("leased".to_owned(), 0));

            let refused = if action == "admit" {
                self.admit_activity_delivery(case.task_id(), case.fence.clone()).await
            } else {
                self.release_activity_delivery(case.task_id(), case.fence.clone()).await
            };
            assert!(refused.is_err(), "{action} under superseded token must be refused");
            assert_eq!(
                self.delivery_test_state(&case).await,
                ("ready".to_owned(), 0),
                "{action} refusal must return unadmitted reservation to queue immediately"
            );
            assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 0);

            // Replacement process immediately receives the task without waiting
            // for any lease expiry and completes it as attempt 1.
            let taken = other
                .poll(poll("original", &name, "takeover"), "activity", "1.20")
                .await
                .unwrap()["task"]
                .clone();
            assert_eq!(taken["task_id"], stray["task_id"]);
            assert_eq!(taken["attempt_number"], 1);
            assert_ne!(taken["activity_attempt_id"], stray["activity_attempt_id"]);
            let admitted = other
                .admit_activity_delivery(case.task_id(), fence(&taken, &replacement))
                .await
                .unwrap();
            assert_eq!(admitted["outcome"], "admitted");
            // Once admitted, a late request with the old token must NOT release it.
            assert!(
                self.admit_activity_delivery(case.task_id(), fence(&taken, &old))
                    .await
                    .is_err()
            );
            assert!(
                self.release_activity_delivery(case.task_id(), fence(&taken, &old))
                    .await
                    .is_err()
            );
            assert_eq!(self.delivery_test_state(&case).await, ("leased".to_owned(), 1));

            let done = other
                .complete_activity(
                    case.task_id(),
                    json!({"lease_owner":"original","activity_attempt_id":taken["activity_attempt_id"],"result":input()}),
                    None,
                    no_carried_poll(),
                )
                .await
                .unwrap();
            assert_eq!(done["recorded"], true);
            assert_eq!(self.delivery_test_event_count(&case, "ActivityStarted").await, 1);
            assert_eq!(self.delivery_test_event_count(&case, "ActivityCompleted").await, 1);
        }
    }

    pub(super) async fn qualify_activity_deliveries(&self, peer: &Self) {
        let first = self.in_namespace("delivery-history");
        let second = peer.in_namespace("delivery-history");
        first.qualify_activity_release_history(&second).await;
        let first = self.in_namespace("delivery-races");
        let second = peer.in_namespace("delivery-races");
        first.qualify_activity_delivery_races(&second).await;
        let first = self.in_namespace("delivery-legacy-replacement");
        let second = peer.in_namespace("delivery-legacy-replacement");
        first.qualify_legacy_replacement(&second).await;
        let first = self.in_namespace("delivery-reservation-lease");
        let second = peer.in_namespace("delivery-reservation-lease");
        first.qualify_reservation_lease_expiry(&second).await;
        let first = self.in_namespace("delivery-reregister-return");
        let second = peer.in_namespace("delivery-reregister-return");
        first.qualify_reregistration_returns_reservation(&second).await;
    }
}

#[tokio::test]
async fn sqlite_activity_delivery_qualification() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("deliveries.sqlite");
    let writer =
        Store::<sqlx::Sqlite>::new(super::sqlite::open(path.to_str().unwrap()).await.unwrap());
    let reader =
        Store::<sqlx::Sqlite>::new(super::sqlite::open(path.to_str().unwrap()).await.unwrap());
    Box::pin(writer.qualify_activity_deliveries(&reader)).await;
    reader.close().await;
    writer.close().await;
}
