//! Server #1688: a signal takes over the run's unclaimed update evaluation
//! only while that task is still unclaimed. A worker that leased it first
//! keeps it, and the signal gets its own task.
use super::store::Store;
use crate::codec::{Value as Payload, ValueCodec};
use serde_json::{Value, json};
use std::collections::BTreeMap;

store_methods! {
    /// A run whose one open task looks like the evaluation a completed
    /// update queues for an unordered condition wait.
    async fn evaluation_fixture(&self, workflow_id: &str) -> (String, String) {
        let input = json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()});
        let started = self.start(json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":"evaluations","input":input}),
            BTreeMap::new(), None, None).await.unwrap();
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        let evaluation = json!({"workflow_wait_kind":"condition","open_wait_id":"wait","condition_wait_id":"wait",
            "resume_source_kind":"condition_input","resume_source_id":"update-applied","workflow_event_type":"UpdateApplied"});
        Self::query("UPDATE workflow_tasks SET payload=$1 WHERE workflow_run_id=$2 AND task_type='workflow'")
            .bind(DB::document(&evaluation)).bind(&run_id).execute(&self.pool).await.unwrap();
        let task = Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow'")
            .bind(&run_id).fetch_one(&self.pool).await.unwrap();
        (run_id, DB::string(&task, "id").unwrap())
    }

    async fn workflow_tasks(&self, run_id: &str) -> Vec<(String, String, Value)> {
        Self::query("SELECT id,status,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' ORDER BY id")
            .bind(run_id).fetch_all(&self.pool).await.unwrap().iter()
            .map(|row| (DB::string(row, "id").unwrap(), DB::string(row, "status").unwrap(), DB::document_row(row, "payload").unwrap()))
            .collect()
    }

    pub(super) async fn qualify_signal_resume_task(&self) {
        let signal = json!({"workflow_wait_kind":"signal","open_wait_id":"signal-application:signal",
            "resume_source_kind":"workflow_signal","resume_source_id":"signal","workflow_signal_id":"signal",
            "signal_name":"approve","workflow_command_id":"command"});

        // Unclaimed: the signal takes the evaluation's row.
        let (run_id, evaluation) = self.evaluation_fixture("retargeted").await;
        let mut tx = self.begin().await.unwrap();
        let found = Self::unclaimed_update_evaluation(&mut tx, &run_id).await.unwrap();
        assert_eq!(found.as_deref(), Some(evaluation.as_str()));
        let task = Self::signal_resume_task(&mut tx, &run_id, "evaluations", found.as_deref(), signal.clone()).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(task, evaluation);
        let tasks = self.workflow_tasks(&run_id).await;
        assert_eq!(tasks.len(), 1, "{tasks:?}");
        assert_eq!(tasks[0].1, "ready");
        assert_eq!(tasks[0].2["resume_source_kind"], "workflow_signal");
        assert!(tasks[0].2[super::condition_resolution_clock::CLOCK]["resolved_at"].is_string());

        // Leased after it was found: the retarget changes nothing, and the
        // signal gets a task of its own, as the pre-#1688 path created.
        let (run_id, evaluation) = self.evaluation_fixture("claimed-between").await;
        let mut tx = self.begin().await.unwrap();
        let found = Self::unclaimed_update_evaluation(&mut tx, &run_id).await.unwrap();
        assert_eq!(found.as_deref(), Some(evaluation.as_str()));
        Self::query("UPDATE workflow_tasks SET status='leased',lease_owner='worker',leased_at=$1,attempt_count=1 WHERE id=$2")
            .bind(DB::bind_time(super::store::now())).bind(&evaluation).execute(&mut *tx).await.unwrap();
        assert!(!Self::retarget_condition_input_task(&mut tx, &run_id, &evaluation, signal.clone()).await.unwrap());
        let task = Self::signal_resume_task(&mut tx, &run_id, "evaluations", found.as_deref(), signal.clone()).await.unwrap();
        tx.commit().await.unwrap();
        assert_ne!(task, evaluation);
        let tasks = self.workflow_tasks(&run_id).await;
        assert_eq!(tasks.len(), 2, "{tasks:?}");
        let claimed = tasks.iter().find(|(id, ..)| *id == evaluation).unwrap();
        assert_eq!(claimed.1, "leased");
        assert_eq!(claimed.2["resume_source_kind"], "condition_input", "the claimed evaluation keeps its payload");
        let own = tasks.iter().find(|(id, ..)| *id == task).unwrap();
        assert_eq!(own.1, "ready");
        assert_eq!(own.2["resume_source_kind"], "workflow_signal");
        assert_eq!(own.2["workflow_signal_id"], "signal");
        assert!(own.2[super::condition_resolution_clock::CLOCK]["resolved_at"].is_string());
    }
}

#[tokio::test]
async fn sqlite_a_signal_retargets_only_an_unclaimed_update_evaluation() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("signal-resume.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_signal_resume_task().await;
    store.close().await;
}
