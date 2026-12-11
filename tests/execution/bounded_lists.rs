//! Server #1691: the operator lists Waterline reads are paged and bounded,
//! describe offers updates the update route admits, an update is read
//! within its run, and a history export can be saved as a download.
use super::*;
use axum::http::HeaderMap;

/// A GET whose body may be larger than `request` reads, with its headers.
async fn read(app: &Router, path: &str) -> (StatusCode, HeaderMap, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("x-namespace", "default")
        .header("x-durable-workflow-control-plane-version", "2")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let body = to_bytes(response.into_body(), 256 * 1024 * 1024).await.unwrap();
    (status, headers, serde_json::from_slice(&body).unwrap())
}

async fn listed(app: &Router, path: &str) -> Value {
    let (status, _, body) = read(app, path).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body
}

/// Each page of a list from `path` with `page_size`, following its tokens.
async fn pages(app: &Router, path: &str, page_size: usize) -> Vec<Value> {
    let separator = if path.contains('?') { '&' } else { '?' };
    let mut pages = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut page_path = format!("{path}{separator}page_size={page_size}");
        if let Some(token) = &token {
            page_path.push_str(&format!("&next_page_token={token}"));
        }
        let page = listed(app, &page_path).await;
        token = page["next_page_token"].as_str().map(str::to_owned);
        pages.push(page);
        if token.is_none() {
            return pages;
        }
        assert!(pages.len() < 10_000, "{path} never ended");
    }
}

fn refused(response: (StatusCode, HeaderMap, Value), status: StatusCode, reason: &str) {
    assert_eq!((response.0, response.2["reason"].as_str()), (status, Some(reason)), "{}", response.2);
}

/// The integers 0 to 19999 as column `n`, in the same SQL on every backend.
fn numbers() -> String {
    let digits = (0..10).map(|digit| format!("SELECT {digit} AS d")).collect::<Vec<_>>().join(" UNION ALL ");
    format!("(SELECT a.d+10*b.d+100*c.d+1000*e.d+10000*f.d AS n FROM ({digits}) a CROSS JOIN ({digits}) b CROSS JOIN ({digits}) c \
        CROSS JOIN ({digits}) e CROSS JOIN (SELECT 0 AS d UNION ALL SELECT 1) f)")
}

/// A constructed row id: `prefix` and the number column, zero-padded.
fn numbered(database: &TestDatabase, prefix: &str, column: &str) -> String {
    match database {
        TestDatabase::Sqlite(_) => format!("printf('{prefix}%06d', {column})"),
        TestDatabase::Postgres { .. } => format!("'{prefix}' || lpad(CAST({column} AS TEXT), 6, '0')"),
        TestDatabase::MySql { .. } => format!("CONCAT('{prefix}', LPAD({column}, 6, '0'))"),
    }
}

async fn register_on(app: &Router, worker: &str, queue: &str) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":queue,
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn queue_names(pages: &[Value]) -> Vec<String> {
    pages
        .iter()
        .flat_map(|page| page["task_queues"].as_array().unwrap().iter())
        .map(|queue| queue["name"].as_str().unwrap().to_owned())
        .collect()
}

// G11: task queues come one bounded page at a time, in byte order of their
// names, whatever the database's collation, and a paused queue with no
// tasks or workers still has its place.
#[tokio::test]
async fn task_queues_are_listed_in_bounded_pages_in_name_byte_order() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (index, queue) in ["gamma", "alpha", "Zeta", "beta-2", "beta"].iter().enumerate() {
        register_on(&app, &format!("queue-worker-{index}"), queue).await;
    }
    let (status, body) = request(&app, "POST", "/api/task-queues/delta/activity-dispatch/pause", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let expected = ["Zeta", "alpha", "beta", "beta-2", "delta", "gamma"];

    // Without page_size the list answers its largest page, as before.
    let whole = listed(&app, "/api/task-queues").await;
    assert_eq!(queue_names(std::slice::from_ref(&whole)), expected);
    assert_eq!(whole["next_page_token"], Value::Null);
    assert_eq!(whole["namespace"], "default");
    assert!(whole["task_queues"][0]["stats"].is_object(), "{whole}");

    for page_size in [1, 2, 4, 5] {
        let walked = pages(&app, "/api/task-queues", page_size).await;
        assert_eq!(queue_names(&walked), expected, "page_size={page_size}");
        assert_eq!(walked.len(), expected.len().div_ceil(page_size), "page_size={page_size}");
        for page in &walked {
            assert!(page["task_queues"].as_array().unwrap().len() <= page_size);
        }
    }
    // A page that ends exactly at the last queue has no continuation.
    let exact = listed(&app, "/api/task-queues?page_size=6").await;
    assert_eq!((exact["task_queues"].as_array().unwrap().len(), exact["next_page_token"].clone()), (6, Value::Null));
    listed(&app, "/api/task-queues?page_size=100").await;
    for size in ["0", "101", "-1", "many"] {
        refused(read(&app, &format!("/api/task-queues?page_size={size}")).await, StatusCode::UNPROCESSABLE_ENTITY, "invalid_page_size");
    }
    refused(read(&app, "/api/task-queues?next_page_token=%25%25").await, StatusCode::BAD_REQUEST, "invalid_page_token");
    runtime.close().await;
    database.remove().await;
}

/// Constructed closed runs numbered 2 through `through` after the started
/// run 1 of `workflow`. The list treats the highest number as current.
async fn add_runs(database: &TestDatabase, workflow: &str, through: i64) {
    let id = numbered(database, "RUN", "s.n");
    database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workflow_runs (id,workflow_instance_id,run_number,workflow_class,workflow_type,status,namespace,queue,started_at,closed_at,created_at,updated_at) \
         SELECT {id},r.workflow_instance_id,s.n,r.workflow_class,r.workflow_type,'completed',r.namespace,r.queue,r.started_at,r.started_at,r.created_at,r.updated_at \
         FROM workflow_runs r CROSS JOIN {} s WHERE r.workflow_instance_id='{workflow}' AND r.run_number=1 AND s.n BETWEEN 2 AND {through}",
        numbers()))).await;
}

fn run_numbers(pages: &[Value]) -> Vec<i64> {
    pages
        .iter()
        .flat_map(|page| page["runs"].as_array().unwrap().iter())
        .map(|run| run["run_number"].as_i64().unwrap())
        .collect()
}

// G12: a run chain of any length is listed in pages, oldest or newest first,
// and the current run is the highest numbered one on whichever page it is.
#[tokio::test]
async fn run_lists_page_in_either_order_and_keep_the_current_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    start(&app, "chain").await;
    add_runs(&database, "chain", 5).await;

    let whole = listed(&app, "/api/workflows/chain/runs").await;
    assert_eq!(run_numbers(std::slice::from_ref(&whole)), [1, 2, 3, 4, 5]);
    assert_eq!((whole["run_count"].clone(), whole["next_page_token"].clone()), (json!(5), Value::Null));
    assert_eq!(whole["control_plane"]["operation"], "list_runs");
    let current: Vec<_> = whole["runs"].as_array().unwrap().iter().map(|run| run["is_current_run"] == true).collect();
    assert_eq!(current, [false, false, false, false, true]);

    let ascending = pages(&app, "/api/workflows/chain/runs", 2).await;
    assert_eq!(run_numbers(&ascending), [1, 2, 3, 4, 5]);
    assert_eq!(ascending.iter().map(|page| page["run_count"].as_i64().unwrap()).collect::<Vec<_>>(), [2, 2, 1]);
    assert_eq!(ascending[0]["control_plane"]["next_page_token"], ascending[0]["next_page_token"]);
    let descending = pages(&app, "/api/workflows/chain/runs?order=desc", 2).await;
    assert_eq!(run_numbers(&descending), [5, 4, 3, 2, 1]);
    assert_eq!(descending[0]["runs"][0]["is_current_run"], true);
    assert_eq!(descending[2]["runs"][0]["is_current_run"], false);
    let exact = listed(&app, "/api/workflows/chain/runs?order=desc&page_size=5").await;
    assert_eq!((run_numbers(std::slice::from_ref(&exact)), exact["next_page_token"].clone()), (vec![5, 4, 3, 2, 1], Value::Null));

    // A token continues only the order that issued it.
    let token = ascending[0]["next_page_token"].as_str().unwrap();
    refused(read(&app, &format!("/api/workflows/chain/runs?order=desc&next_page_token={token}")).await,
        StatusCode::BAD_REQUEST, "invalid_page_token");
    refused(read(&app, "/api/workflows/chain/runs?order=newest").await, StatusCode::UNPROCESSABLE_ENTITY, "invalid_order");
    for size in ["0", "1025"] {
        refused(read(&app, &format!("/api/workflows/chain/runs?page_size={size}")).await, StatusCode::UNPROCESSABLE_ENTITY, "invalid_page_size");
    }
    refused(read(&app, "/api/workflows/missing/runs?page_size=1").await, StatusCode::NOT_FOUND, "instance_not_found");
    runtime.close().await;
    database.remove().await;
}

// G12: past the 1,024 runs the list used to refuse with 503, the default
// page is those 1,024 runs and the rest follow.
#[tokio::test]
async fn a_run_chain_over_the_old_budget_is_paged_instead_of_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    start(&app, "long-chain").await;
    add_runs(&database, "long-chain", 1100).await;
    let first = listed(&app, "/api/workflows/long-chain/runs").await;
    assert_eq!(first["run_count"], 1024);
    assert_eq!(first["runs"][1023]["run_number"], 1024);
    assert!(first["runs"].as_array().unwrap().iter().all(|run| run["is_current_run"] == false));
    let token = first["next_page_token"].as_str().expect("a continuation past 1,024 runs");
    let rest = listed(&app, &format!("/api/workflows/long-chain/runs?next_page_token={token}")).await;
    assert_eq!((rest["run_count"].clone(), rest["next_page_token"].clone()), (json!(76), Value::Null));
    assert_eq!((rest["runs"][75]["run_number"].clone(), rest["runs"][75]["is_current_run"].clone()), (json!(1100), json!(true)));
    let newest = listed(&app, "/api/workflows/long-chain/runs?order=desc&page_size=1").await;
    assert_eq!((newest["runs"][0]["run_number"].clone(), newest["runs"][0]["is_current_run"].clone()), (json!(1100), json!(true)));
    runtime.close().await;
    database.remove().await;
}

/// A run with five activities scheduled in one workflow task, and the path
/// of its activity listing.
async fn five_activities(app: &Router, workflow: &str) -> (Value, String) {
    register(app, "listing-worker", json!(["echo"]), json!(["listed-activity"])).await;
    let started = start(app, workflow).await;
    let task = poll(app, "listing-worker", "workflow").await;
    let commands: Vec<Value> = (0..5)
        .map(|index| json!({"type":"schedule_activity","activity_type":"listed-activity",
            "arguments":envelope(Payload::Array(vec![Payload::Long(index)])),"start_to_close_timeout":120}))
        .collect();
    let (status, body) = finish_task(app, &task, json!(commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let path = format!("/api/workflows/{workflow}/runs/{}/activities", started["run_id"].as_str().unwrap());
    (started, path)
}

fn activities(pages: &[Value]) -> Vec<Value> {
    pages.iter().flat_map(|page| page["activities"].as_array().unwrap().iter().cloned()).collect()
}

// G13: activity pages are exact slices of the whole listing, in its order,
// for typed, history-only and row-only activities alike, including an
// ordering tie between two activities with the same sequence.
#[tokio::test]
async fn activity_pages_are_exact_slices_of_the_whole_listing() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, path) = five_activities(&app, "activity-pages").await;
    poll(&app, "listing-worker", "activity").await;
    let whole = listed(&app, &path).await;
    let typed = whole["activities"].as_array().unwrap().clone();
    assert_eq!(typed.len(), 5, "{whole}");
    assert_eq!(whole["next_page_token"], Value::Null);
    // Deliberately constructed reader controls: the second activity keeps
    // only its history, and a row-only activity takes its sequence.
    let second = typed[1]["id"].as_str().unwrap().to_owned();
    let shared = typed[1]["sequence"].as_i64().unwrap();
    database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM activity_executions WHERE id='{second}'"))).await;
    let run = started["run_id"].as_str().unwrap();
    for (id, sequence) in [("01ROWONLYACTIVITY000000001", shared), ("01ROWONLYACTIVITY000000002", 40)] {
        database.execute(sqlx::AssertSqlSafe(format!(
            "INSERT INTO activity_executions (id,workflow_run_id,sequence,activity_class,activity_type,status,attempt_count,created_at,updated_at) \
             VALUES ('{id}','{run}',{sequence},'listed-activity','listed-activity','pending',1,'2026-11-01 00:00:00','2026-11-01 00:00:00')"))).await;
    }
    let whole = listed(&app, &path).await;
    let all = whole["activities"].as_array().unwrap().clone();
    assert_eq!(all.len(), 7, "{whole}");
    assert!(all.iter().any(|activity| activity["id"] == json!(second) && activity["history_authority"] == "typed_history"));
    assert_eq!(all.iter().filter(|activity| activity["sequence"] == shared).count(), 2, "{whole}");
    assert_eq!(all[6]["id"], "01ROWONLYACTIVITY000000002");
    assert_eq!(all[6]["history_authority"], "mutable_open_fallback");
    for page_size in [1, 2, 3, 6, 7] {
        let walked = pages(&app, &path, page_size).await;
        assert_eq!(activities(&walked), all, "page_size={page_size}");
        assert_eq!(walked.len(), 7_usize.div_ceil(page_size), "page_size={page_size}");
        for page in &walked {
            assert_eq!((page["workflow_id"].as_str(), page["run_id"].as_str()), (Some("activity-pages"), Some(run)));
        }
    }
    for size in ["0", "10001", "x"] {
        refused(read(&app, &format!("{path}?page_size={size}")).await, StatusCode::UNPROCESSABLE_ENTITY, "invalid_page_size");
    }
    let foreign = durable_workflow_server_page_token("orders");
    refused(read(&app, &format!("{path}?next_page_token={foreign}")).await, StatusCode::BAD_REQUEST, "invalid_page_token");
    refused(read(&app, "/api/workflows/activity-pages/runs/01MISSINGRUN00000000000000/activities?page_size=1").await,
        StatusCode::NOT_FOUND, "run_not_found");
    runtime.close().await;
    database.remove().await;
}

/// A token in the opaque form the server issues, for a key it never issued
/// for this list.
fn durable_workflow_server_page_token(key: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key)
}

/// Pads the stored payload of `run`'s history event at `sequence` with
/// `bytes` characters.
async fn pad_history(database: &TestDatabase, run: &str, sequence: i64, bytes: usize) {
    let half = bytes / 2;
    database.execute(sqlx::AssertSqlSafe(match database {
        TestDatabase::Sqlite(_) => format!("UPDATE workflow_history_events SET payload=json_set(payload,'$.fixture_padding',hex(zeroblob({half}))) WHERE workflow_run_id='{run}' AND sequence={sequence}"),
        TestDatabase::Postgres { .. } => format!("UPDATE workflow_history_events SET payload=jsonb_set(CAST(payload AS jsonb),'{{fixture_padding}}',to_jsonb(repeat('x',{bytes}))) WHERE workflow_run_id='{run}' AND sequence={sequence}"),
        TestDatabase::MySql { .. } => format!("UPDATE workflow_history_events SET payload=JSON_SET(payload,'$.fixture_padding',REPEAT('x',{bytes})) WHERE workflow_run_id='{run}' AND sequence={sequence}"),
    })).await;
}

// G13: the 8 MiB history budget applies to each page, so a run whose whole
// listing is over budget is still read in smaller pages, and a page over
// budget is refused whole. One event larger than the budget fits no page
// and is never read, so every page of that run is refused.
#[tokio::test]
async fn the_activity_read_budget_applies_per_page() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, path) = five_activities(&app, "activity-budget").await;
    let run = started["run_id"].as_str().unwrap();
    let before = listed(&app, &path).await["activities"].as_array().unwrap().clone();
    // Activities are scheduled, and listed, in command order.
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let scheduled: Vec<i64> = history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ActivityScheduled")
        .map(|event| event["sequence"].as_i64().unwrap())
        .collect();
    assert_eq!(scheduled.len(), 5);
    for sequence in &scheduled[3..] {
        pad_history(&database, run, *sequence, 4 * 1024 * 1024).await;
    }
    refused(read(&app, &path).await, StatusCode::PAYLOAD_TOO_LARGE, "activity_metadata_exceeds_read_budget");
    let singles = pages(&app, &path, 1).await;
    assert_eq!(activities(&singles), before);
    let pairs = pages(&app, &path, 2).await;
    assert_eq!(activities(&pairs), before);
    let first = listed(&app, &format!("{path}?page_size=3")).await;
    assert_eq!(first["activities"].as_array().unwrap()[..], before[..3]);
    let token = first["next_page_token"].as_str().unwrap();
    let refusal = read(&app, &format!("{path}?page_size=3&next_page_token={token}")).await;
    assert!(refusal.2.get("activities").is_none(), "{}", refusal.2);
    refused(refusal, StatusCode::PAYLOAD_TOO_LARGE, "activity_metadata_exceeds_read_budget");

    pad_history(&database, run, scheduled[0], 8 * 1024 * 1024 + 2).await;
    refused(read(&app, &format!("{path}?page_size=1")).await, StatusCode::PAYLOAD_TOO_LARGE, "activity_metadata_exceeds_read_budget");
    let later = singles[1]["next_page_token"].as_str().unwrap();
    refused(read(&app, &format!("{path}?page_size=1&next_page_token={later}")).await,
        StatusCode::PAYLOAD_TOO_LARGE, "activity_metadata_exceeds_read_budget");
    runtime.close().await;
    database.remove().await;
}

// G13: more activities than the 10,000 the listing used to refuse past are
// listed: the default page holds 10,000 and the rest follow.
#[tokio::test]
async fn activities_past_the_old_row_budget_are_paged_instead_of_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "many-activities").await;
    let run = started["run_id"].as_str().unwrap();
    // Constructed open rows without history (diagnostic fallback).
    let id = numbered(&database, "ACT", "s.n");
    database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO activity_executions (id,workflow_run_id,sequence,activity_class,activity_type,status,attempt_count,created_at,updated_at) \
         SELECT {id},'{run}',s.n+1,'listed-activity','listed-activity','pending',1,'2026-11-01 00:00:00','2026-11-01 00:00:00' FROM {} s WHERE s.n<10050",
        numbers()))).await;
    let path = format!("/api/workflows/many-activities/runs/{run}/activities");
    let first = listed(&app, &path).await;
    let listed_first = first["activities"].as_array().unwrap();
    assert_eq!(listed_first.len(), 10_000);
    assert_eq!((listed_first[0]["sequence"].clone(), listed_first[9_999]["sequence"].clone()), (json!(1), json!(10_000)));
    let token = first["next_page_token"].as_str().expect("a continuation past 10,000 activities");
    let rest = listed(&app, &format!("{path}?next_page_token={token}")).await;
    let listed_rest = rest["activities"].as_array().unwrap();
    assert_eq!((listed_rest.len(), rest["next_page_token"].clone()), (50, Value::Null));
    assert_eq!((listed_rest[0]["sequence"].clone(), listed_rest[49]["sequence"].clone()), (json!(10_001), json!(10_050)));
    runtime.close().await;
    database.remove().await;
}

/// `count` constructed closed workflows `{prefix}000000`.. with one run
/// each, copied from the started workflow `seed`.
async fn add_workflows(database: &TestDatabase, prefix: &str, count: i64) {
    let instance = numbered(database, prefix, "s.n");
    let run = numbered(database, &format!("{prefix}R"), "s.n");
    database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workflow_instances (id,workflow_class,workflow_type,namespace,created_at,updated_at) \
         SELECT {instance},i.workflow_class,i.workflow_type,i.namespace,i.created_at,i.updated_at FROM workflow_instances i CROSS JOIN {} s WHERE i.id='seed' AND s.n<{count}",
        numbers()))).await;
    database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workflow_runs (id,workflow_instance_id,run_number,workflow_class,workflow_type,status,namespace,queue,started_at,closed_at,created_at,updated_at) \
         SELECT {run},{instance},1,r.workflow_class,r.workflow_type,'completed',r.namespace,r.queue,r.started_at,r.started_at,r.created_at,r.updated_at \
         FROM workflow_runs r CROSS JOIN {} s WHERE r.workflow_instance_id='seed' AND s.n<{count}",
        numbers()))).await;
}

// G15: the workflow list can count the runs its filters select, up to a
// bound it names, and says when the count stopped there.
#[tokio::test]
async fn the_workflow_list_counts_matching_runs_up_to_its_bound() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    start(&app, "seed").await;
    add_workflows(&database, "CNA", 3).await;
    let counted = listed(&app, "/api/workflows?count=bounded&page_size=1").await;
    assert_eq!(counted["count"], json!({"value":4,"exact":true,"limit":10000}));
    assert_eq!(counted["workflow_count"], 1);
    assert!(listed(&app, "/api/workflows").await.get("count").is_none());
    let completed = listed(&app, "/api/workflows?count=bounded&status=completed").await;
    assert_eq!(completed["count"], json!({"value":3,"exact":true,"limit":10000}));
    let queried = listed(&app, "/api/workflows?count=bounded&query=WorkflowId%20%3D%20%22seed%22").await;
    assert_eq!(queried["count"], json!({"value":1,"exact":true,"limit":10000}));
    let (status, _, body) = read(&app, "/api/workflows?count=all").await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed")), "{body}");
    assert!(body["errors"]["count"].is_array(), "{body}");

    // Past the bound the count stops at it and says so.
    add_workflows(&database, "CNB", 10_050).await;
    let capped = listed(&app, "/api/workflows?count=bounded&page_size=1").await;
    assert_eq!(capped["count"], json!({"value":10000,"exact":false,"limit":10000}));
    let queried = listed(&app, "/api/workflows?count=bounded&page_size=1&query=WorkflowType%20%3D%20%22echo%22").await;
    assert_eq!(queried["count"], json!({"value":10000,"exact":false,"limit":10000}));
    let narrow = listed(&app, "/api/workflows?count=bounded&query=CNB000007").await;
    assert_eq!(narrow["count"], json!({"value":1,"exact":true,"limit":10000}));
    runtime.close().await;
    database.remove().await;
}

async fn described(app: &Router, path: &str) -> Value {
    let (status, body) = request(app, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

// G9: describe offers Update exactly when the update route would admit one:
// the current open run with a contract that declares an update.
#[tokio::test]
async fn describe_offers_updates_the_update_route_admits() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    // A run started before any worker has no contract until its first task.
    let early = start(&app, "early-updatable").await;
    assert_eq!(described(&app, "/api/workflows/early-updatable").await["actions"]["can_update"], false);
    update_worker(&app, "update-describer").await;
    open_update_wait(&app, "update-describer").await;
    let current = described(&app, "/api/workflows/early-updatable").await;
    assert_eq!(current["actions"]["can_update"], true, "{current}");
    let selected = described(&app, &format!("/api/workflows/early-updatable/runs/{}", early["run_id"].as_str().unwrap())).await;
    assert_eq!(selected["actions"]["can_update"], true);
    let (status, admitted) = request(&app, "POST", "/api/workflows/early-updatable/update/set",
        json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");

    // A start that captured a contract offers updates at once; a closed run
    // offers none.
    start(&app, "captured-updatable").await;
    assert_eq!(described(&app, "/api/workflows/captured-updatable").await["actions"]["can_update"], true);
    let (status, body) = request(&app, "POST", "/api/workflows/captured-updatable/terminate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(described(&app, "/api/workflows/captured-updatable").await["actions"]["can_update"], false);

    // A contract that declares no update offers none.
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({
        "worker_id":"update-describer","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"signals":["finish"],"updates":[],"update_contracts":[]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    start(&app, "no-updates").await;
    assert_eq!(described(&app, "/api/workflows/no-updates").await["actions"]["can_update"], false);
    let (status, refused) = request(&app, "POST", "/api/workflows/no-updates/update/set",
        json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    runtime.close().await;
    database.remove().await;
}

// G16: an update is read within its run as within its workflow, and only
// within its own run.
#[tokio::test]
async fn an_update_is_read_within_its_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "run-reader").await;
    let started = start(&app, "run-update-reader").await;
    open_update_wait(&app, "run-reader").await;
    let (status, accepted) = request(&app, "POST", "/api/workflows/run-update-reader/update/set",
        json!({"input":envelope(Payload::Array(vec![Payload::Long(7)])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let update = accepted["update_id"].as_str().unwrap();
    let run = started["run_id"].as_str().unwrap();
    let (instance_status, instance) = request(&app, "GET", &format!("/api/workflows/run-update-reader/updates/{update}"), Value::Null).await;
    let (run_status, scoped) = request(&app, "GET", &format!("/api/workflows/run-update-reader/runs/{run}/updates/{update}"), Value::Null).await;
    assert_eq!((run_status, instance_status), (StatusCode::ACCEPTED, StatusCode::ACCEPTED), "{scoped}");
    assert_eq!(scoped, instance);
    assert_eq!(scoped["update_status"], "accepted");
    let (status, timed_out) = request(&app, "GET",
        &format!("/api/workflows/run-update-reader/runs/{run}/updates/{update}?wait_for=completed&wait_timeout_seconds=1"), Value::Null).await;
    assert_eq!((status, timed_out["wait_timed_out"].clone()), (StatusCode::ACCEPTED, json!(true)), "{timed_out}");
    for (path, run_id) in [
        (format!("/api/workflows/run-update-reader/runs/01OTHERRUN0000000000000000/updates/{update}"), json!("01OTHERRUN0000000000000000")),
        (format!("/api/workflows/run-update-reader/runs/{run}/updates/01UNKNOWNUPDATE0000000000"), json!(run)),
        (format!("/api/workflows/other/runs/{run}/updates/{update}"), json!(run)),
    ] {
        let (status, body) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!((status, body["reason"].as_str(), body["run_id"].clone()), (StatusCode::NOT_FOUND, Some("update_not_found"), run_id), "{body}");
    }
    let (status, body) = request(&app, "GET", &format!("/api/workflows/run-update-reader/runs/{run}/updates/{update}?wait_for=later"), Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    runtime.close().await;
    database.remove().await;
}

// G17: `download=1` saves the same export bundle as an attachment.
#[tokio::test]
async fn a_history_export_can_be_downloaded_as_an_attachment() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = start(&app, "exported").await;
    let path = format!("/api/workflows/exported/runs/{}/history/export", started["run_id"].as_str().unwrap());
    let (status, headers, plain) = read(&app, &path).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    assert!(headers.get("content-disposition").is_none());
    let (status, headers, downloaded) = read(&app, &format!("{path}?download=1")).await;
    assert_eq!(status, StatusCode::OK, "{downloaded}");
    let run = started["run_id"].as_str().unwrap();
    assert_eq!(headers["content-disposition"],
        format!("attachment; filename=\"exported-{run}-history.json\"; filename*=UTF-8''exported-{run}-history.json").as_str());
    assert!(headers["content-type"].to_str().unwrap().starts_with("application/json"));
    for field in ["schema", "schema_version", "workflow", "history_events"] {
        assert_eq!(downloaded[field], plain[field], "{field}");
    }
    let (status, headers, body) = read(&app, &format!("{path}?download=true&schema_version=2")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(headers.get("content-disposition").is_some());
    let (_, headers, _) = read(&app, &format!("{path}?download=0")).await;
    assert!(headers.get("content-disposition").is_none());
    refused(read(&app, &format!("{path}?download=yes")).await, StatusCode::UNPROCESSABLE_ENTITY, "invalid_download");
    runtime.close().await;
    database.remove().await;
}
