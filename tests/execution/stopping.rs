//! The Server is told to stop while workers wait for work.
use super::*;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Held polls used to keep the Server for up to 30 seconds. A task that was
/// handed out in that time stood still until its lease ended, because the
/// worker could no longer deliver the result.
#[tokio::test]
async fn held_polls_end_when_the_server_is_told_to_stop() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "stopping", json!(["order"]), json!(["ship"])).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn({
        let (app, runtime) = (app.clone(), runtime.clone());
        async move {
            durable_workflow_server::runtime::http_server::serve(listener, app, Duration::from_secs(30), async {
                let _ = stopped.await;
                runtime.end_polls();
            }).await.unwrap();
        }
    });
    let mut polls = Vec::new();
    for kind in ["workflow", "activity", "query"] {
        polls.push(tokio::spawn(async move {
            let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
            let body = json!({"worker_id":"stopping","task_queue":"test","timeout_seconds":30}).to_string();
            client.write_all(format!("POST /api/worker/{kind}-tasks/poll HTTP/1.1\r\nHost: localhost\r\n\
                Authorization: Bearer test-token\r\nX-Namespace: default\r\nX-Durable-Workflow-Protocol-Version: 1.20\r\n\
                Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            answer
        }));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(polls.iter().all(|poll| !poll.is_finished()), "the polls wait for work");
    let asked = Instant::now();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), server).await.expect("the Server stops at once").unwrap();
    for poll in polls {
        let answer = poll.await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200") && answer.contains("\"task\":null"), "{answer}");
    }
    assert!(asked.elapsed() < Duration::from_secs(3));
    runtime.close().await;
    database.remove().await;
}
