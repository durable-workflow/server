use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use durable_workflow_server::runtime::QueryTaskConfig;
use std::time::Duration;
use tokio::time::timeout;

fn with_history_timeout(runtime: Runtime, seconds: i64) -> Router {
    router(runtime.with_query_task_config(QueryTaskConfig {
        worker_poll_timeout_seconds: seconds,
        ..Default::default()
    }))
}

async fn history_paths(app: &Router, workflow: &str) -> (String, String, i64) {
    let started = start(app, workflow).await;
    let run = started["run_id"].as_str().unwrap();
    let path = format!("/api/workflows/{workflow}/runs/{run}/history");
    let (status, page) = request(app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let last = page["events"].as_array().unwrap().last().unwrap()["sequence"]
        .as_i64()
        .unwrap();
    let tail = format!(
        "{path}?next_page_token={}",
        STANDARD.encode(last.to_string())
    );
    (path, tail, last)
}

#[tokio::test]
async fn history_wait_times_out_with_an_empty_page_and_skips_wait_for_ready_events() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = with_history_timeout(runtime.clone(), 1);
    let (path, tail, last) = history_paths(&app, "history-timeout").await;
    let wait = format!("{tail}&wait_new_event=1");
    let response = request(&app, "GET", &wait, Value::Null);
    tokio::pin!(response);
    assert!(
        timeout(Duration::from_millis(750), &mut response)
            .await
            .is_err()
    );
    let (status, page) = timeout(Duration::from_secs(3), response).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["events"], json!([]), "{page}");
    assert_eq!(
        page["next_page_token"],
        json!(STANDARD.encode(last.to_string())),
        "{page}"
    );

    for flag in [
        "",
        "&wait_new_event=0",
        "&wait_new_event=",
        "&wait_new_event=%20",
        "&unrelated=yes",
    ] {
        let (status, page) = timeout(
            Duration::from_millis(750),
            request(&app, "GET", &format!("{tail}{flag}"), Value::Null),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["events"], json!([]), "{page}");
        assert!(page["next_page_token"].is_null(), "{flag}: {page}");
    }

    let (status, page) = timeout(
        Duration::from_millis(750),
        request(
            &app,
            "GET",
            &format!("{path}?page_size=1&wait_new_event=1"),
            Value::Null,
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["events"][0]["event_type"], "StartAccepted", "{page}");
    assert!(page["next_page_token"].is_string(), "{page}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn history_wait_observes_commits_on_the_same_node_and_another_node() {
    for same_node in [true, false] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = with_history_timeout(runtime.clone(), 8);
        let writer_runtime = if same_node {
            runtime.clone()
        } else {
            database.open().await.unwrap()
        };
        let writer = router(writer_runtime.clone());
        let (_, tail, last) = history_paths(&app, "history-signal").await;
        let wait = format!("{tail}&wait_new_event=1");
        let response = request(&app, "GET", &wait, Value::Null);
        tokio::pin!(response);
        assert!(
            timeout(Duration::from_millis(100), &mut response)
                .await
                .is_err()
        );
        let (status, receipt) = request(
            &writer,
            "POST",
            "/api/workflows/history-signal/signal/wake",
            json!([]),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        let (status, page) = timeout(Duration::from_secs(3), response).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{page}");
        let events = page["events"].as_array().unwrap();
        assert_eq!(events[0]["sequence"], last + 1, "{page}");
        assert_eq!(events[0]["event_type"], "SignalReceived", "{page}");
        if !same_node {
            writer_runtime.close().await;
        }
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn history_wait_validates_nullable_boolean_and_matches_the_requested_run_scope() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = with_history_timeout(runtime.clone(), 8);
    let (path, _, _) = history_paths(&app, "scoped-history").await;
    for query in [
        "wait_new_event=2",
        "wait_new_event=yes",
    ] {
        let (status, page) = request(&app, "GET", &format!("{path}?{query}"), Value::Null).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {page}");
        assert_eq!(
            page["errors"]["wait_new_event"],
            json!(["The wait new event field must be true or false."]),
            "{page}"
        );
    }
    let other_workflow = path.replace("/scoped-history/", "/unrelated/");
    let (status, page) = timeout(
        Duration::from_secs(2),
        request(
            &app,
            "GET",
            &format!("{other_workflow}?wait_new_event=1"),
            Value::Null,
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{page}");
    assert_eq!(page["reason"], "run_not_found");
    runtime.close().await;
    database.remove().await;
}

/// Server #2030: `wait_new_event=1` returns a tail `next_page_token` on the
/// final page of an open run so callers can follow it, while plain reads and
/// closed runs return `null`.
#[tokio::test]
async fn history_wait_returns_tail_token_for_open_runs_and_null_once_closed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = with_history_timeout(runtime.clone(), 8);
    let started = start(&app, "follow-run").await;
    let run = started["run_id"].as_str().unwrap();
    let path = format!("/api/workflows/follow-run/runs/{run}/history");

    // Plain read without wait_new_event keeps next_page_token: null.
    let (status, plain) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    assert!(plain["next_page_token"].is_null(), "{plain}");
    let last = plain["events"].as_array().unwrap().last().unwrap()["sequence"]
        .as_i64()
        .unwrap();

    // wait_new_event=1 on the open run returns a token pointing at the last event.
    let (status, initial) = request(&app, "GET", &format!("{path}?wait_new_event=1"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    let token = initial["next_page_token"]
        .as_str()
        .expect("open run wait_new_event=1 returns a tail token")
        .to_owned();
    assert_eq!(token, STANDARD.encode(last.to_string()), "{initial}");

    // Following with that token waits for the next event and returns a new token.
    let follow_url = format!("{path}?next_page_token={token}&wait_new_event=1");
    let following = request(&app, "GET", &follow_url, Value::Null);
    tokio::pin!(following);
    assert!(timeout(Duration::from_millis(100), &mut following).await.is_err());
    let (status, receipt) = request(&app, "POST", "/api/workflows/follow-run/signal/ping", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    let (status, next_page) = timeout(Duration::from_secs(3), following).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{next_page}");
    let events = next_page["events"].as_array().unwrap();
    assert_eq!(events[0]["event_type"], "SignalReceived", "{next_page}");
    let after_signal = events.last().unwrap()["sequence"].as_i64().unwrap();
    let next_token = next_page["next_page_token"]
        .as_str()
        .expect("open run keeps issuing tail token")
        .to_owned();
    assert_eq!(next_token, STANDARD.encode(after_signal.to_string()), "{next_page}");

    // Once the run closes, wait_new_event=1 ends with next_page_token: null.
    let (status, terminated) = request(
        &app,
        "POST",
        "/api/workflows/follow-run/terminate",
        json!({"reason": "done"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{terminated}");
    let (status, final_page) = request(
        &app,
        "GET",
        &format!("{path}?next_page_token={next_token}&wait_new_event=1"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{final_page}");
    assert!(
        final_page["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["event_type"] == "WorkflowTerminated"),
        "{final_page}"
    );
    assert!(final_page["next_page_token"].is_null(), "{final_page}");

    runtime.close().await;
    database.remove().await;
}
