//! Server #1916: what one worker answer spends on `server_capabilities`,
//! from the handler's envelope to the bytes the digest layer returns. Each
//! answer is built as its handler builds it, then runs through the worker
//! envelope and the digest layer. Opt-level 3:
//!
//! `cargo test --release --lib capabilities_bench -- --ignored --nocapture`
use axum::{Json, Router, body::Body, extract::Request, middleware::{self, Next}, response::Response, routing::post};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ITERATIONS: u32 = 2_000;

/// What a handler puts in `server_capabilities`.
fn capabilities() -> Value {
    super::store::capabilities_slot()
}

/// A leased workflow task of about 3.5 KB: a short history with payloads.
fn task() -> Value {
    let events: Vec<Value> = (0..12)
        .map(|sequence| json!({"id": format!("01JF{sequence:022}"), "sequence": sequence + 1,
            "event_type": "ActivityCompleted", "recorded_at": "2026-12-18T10:00:00.000000Z",
            "payload": {"activity_execution_id": format!("01JFA{sequence:021}"), "result": {"codec": "avro", "blob": "wwHioz3/VYAiNwIOAg=="}}}))
        .collect();
    json!({"task_id": "01JFTASK000000000000000000", "workflow_id": "bench", "run_id": "01JFRUN0000000000000000000",
        "workflow_type": "echo", "workflow_task_attempt": 1, "lease_owner": "bench-worker",
        "lease_expires_at": "2026-12-18T10:05:00.000000Z", "history_events": events, "task_kind": "workflow"})
}

async fn envelope(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    super::http::finish_answer(response, true, "x-durable-workflow-protocol-version", super::WORKER_PROTOCOL_VERSION).await
}

fn app() -> Router {
    Router::new()
        // `Store::no_task_answer`.
        .route("/api/worker/workflow-tasks/poll/empty", post(|| async {
            Json(json!({"task": null, "poll_status": "empty", "server_capabilities": capabilities()}))
        }))
        // `Store::poll`, a claimed task.
        .route("/api/worker/workflow-tasks/poll/leased", post(|| async {
            let mut answer = serde_json::Map::new();
            answer.insert("task".into(), task());
            answer.insert("poll_status".into(), json!("leased"));
            let mut answer = Value::Object(answer);
            answer["server_capabilities"] = capabilities();
            Json(answer)
        }))
        // A workflow completion carrying an activity poll: the carried
        // answer, then `worker_response`.
        .route("/api/worker/workflow-tasks/t/complete", post(|| async {
            let answer = super::carried_polls::bench_leased_activity(task(), capabilities());
            let answer = json!({"outcome": "completed", "recorded": true, "activity_poll": answer});
            Json(super::http::worker_response(answer))
        }))
        .layer(middleware::from_fn(envelope))
        .layer(middleware::from_fn(super::capabilities_digest::elide))
}

async fn call(app: &Router, path: &str, held: Option<&str>) -> usize {
    let mut request = axum::http::Request::builder().method("POST").uri(path);
    if let Some(held) = held {
        request = request.header(super::capabilities_digest::HEADER, held);
    }
    let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().len()
}

#[tokio::test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
async fn capabilities_bench() {
    let app = app();
    let current = super::capabilities_digest::digest(&super::store::capabilities().to_string());
    println!("| Answer | Header | Bytes | µs per answer |");
    println!("| --- | --- | ---: | ---: |");
    for (name, path) in [
        ("Empty workflow poll", "/api/worker/workflow-tasks/poll/empty"),
        ("Leased workflow poll", "/api/worker/workflow-tasks/poll/leased"),
        ("Completion carrying an activity poll", "/api/worker/workflow-tasks/t/complete"),
    ] {
        for (label, held) in [("none", None), ("stale digest", Some("none")), ("current digest", Some(current.as_str()))] {
            let mut bytes = 0;
            for _ in 0..200 {
                bytes = call(&app, path, held).await;
            }
            let started = std::time::Instant::now();
            for _ in 0..ITERATIONS {
                std::hint::black_box(call(&app, path, held).await);
            }
            let micros = started.elapsed().as_secs_f64() * 1e6 / f64::from(ITERATIONS);
            println!("| {name} | {label} | {bytes} | {micros:.1} |");
        }
    }
}
