use super::*;

/// Runs that 3.76.0 and earlier copied from Waterline 1 stay readable and take
/// no command: no stream, signal, task or history row is written for them.
#[tokio::test]
async fn a_run_copied_from_waterline_1_is_read_only() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let run = start(&app, "copied").await;
    database.execute("UPDATE workflow_runs SET import_source='waterline_v1_projection'").await;
    let run_id = run["run_id"].as_str().unwrap();
    let base = "/api/workflows/copied";
    let before = table_counts(&database).await;
    let (status, described) = request(&app, "GET", base, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    for (path, body) in [
        (format!("{base}/message-streams/orders/messages"), json!({"message_id":"m-1","input":["x"]})),
        (format!("{base}/runs/{run_id}/streams/tokens/items"), json!({"items":[{"payload":"x","idempotency_key":"k1"}]})),
        (format!("{base}/runs/{run_id}/streams/tokens/close"), json!({})),
        (format!("{base}/signal/go"), json!({})),
        (format!("{base}/query/state"), json!({})),
        (format!("{base}/update/change"), json!({})),
        (format!("{base}/cancel"), json!({})),
        (format!("{base}/terminate"), json!({})),
    ] {
        let (status, refusal) = request(&app, "POST", &path, body).await;
        assert_eq!((status, &refusal["reason"]), (StatusCode::CONFLICT, &json!("v1_projection_read_only")), "{path}: {refusal}");
    }
    let (status, refusal) = request(&app, "POST", &format!("{base}/request-cancellation"), json!({})).await;
    assert_eq!((status, &refusal["reason"]), (StatusCode::CONFLICT, &json!("legacy_v1_operation_not_supported")), "{refusal}");
    assert_eq!(table_counts(&database).await, before);
}
