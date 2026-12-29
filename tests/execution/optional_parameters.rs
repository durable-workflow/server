//! Server #2263: a signal, an update and a query take every argument list
//! that the handler's declaration allows, whether the run started before or
//! after its worker had registered.
use super::*;

fn parameter(name: &str, kind: Value, default: Option<Value>, nullable: bool, variadic: bool) -> Value {
    json!({"name":name,"position":0,"type":kind,"required":default.is_none() && !variadic,"variadic":variadic,
        "default_available":default.is_some(),"default":default,"allows_null":nullable})
}

/// The parameters of a handler, the argument lists it takes, and those that
/// certainly don't fit.
type Form = (&'static str, Vec<Value>, Vec<Vec<Payload>>, Vec<Vec<Payload>>);

fn forms() -> Vec<Form> {
    let one = |kind: &str, default: Option<Value>, nullable: bool| vec![parameter("n", json!(kind), default, nullable, false)];
    let (five, text, null) = (Payload::Long(5), Payload::String("five".into()), Payload::Null);
    let list = |values: &[&Payload]| values.iter().map(|value| (*value).clone()).collect::<Vec<_>>();
    vec![
        ("required", one("int", None, false), vec![list(&[&five])], vec![vec![], list(&[&text]), list(&[&null]), list(&[&five, &five])]),
        ("defaulted", one("int", Some(json!(0)), false), vec![vec![], list(&[&five])], vec![list(&[&text]), list(&[&null]), list(&[&five, &five])]),
        ("null_default", one("?int", Some(Value::Null), true), vec![vec![], list(&[&five]), list(&[&null])], vec![list(&[&text])]),
        ("nullable", one("?int", None, true), vec![list(&[&five]), list(&[&null])], vec![vec![], list(&[&text])]),
        // As Python declares `int | None = None`.
        ("python_optional", one("int|null", Some(Value::Null), true), vec![vec![], list(&[&five]), list(&[&null])], vec![list(&[&text])]),
        ("union", one("string|int", None, false), vec![list(&[&five]), list(&[&text])], vec![list(&[&Payload::Boolean(true)]), list(&[&null])]),
        ("class", one("App\\Level", None, false), vec![list(&[&five]), list(&[&text])], vec![vec![], list(&[&null])]),
        ("untyped", vec![parameter("n", Value::Null, None, true, false)], vec![list(&[&five]), list(&[&null])], vec![vec![]]),
        ("second_defaulted", vec![parameter("a", json!("string"), None, false, false), parameter("n", json!("int"), Some(json!(1)), false, false)],
            vec![list(&[&text]), list(&[&text, &five])], vec![vec![], list(&[&text, &text])]),
        ("defaulted_then_rest", vec![parameter("n", json!("int"), Some(json!(1)), false, false), parameter("rest", json!("int"), None, false, true)],
            vec![vec![], list(&[&five]), list(&[&five, &five, &five])], vec![list(&[&five, &text])]),
    ]
}

async fn send(app: &Router, route: &str, name: &str, values: &[Payload]) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/optional/{route}/{name}"), json!({"input":envelope(Payload::Array(values.to_vec()))})).await
}

#[tokio::test]
async fn signals_updates_and_queries_take_every_declared_form() {
    for early in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        if early {
            start(&app, "optional").await;
            // Nothing is declared yet, so nothing is refused.
            assert_eq!(send(&app, "signal", "defaulted", &[]).await.0, StatusCode::ACCEPTED);
        }
        let mut names: Vec<_> = forms().iter().map(|form| form.0).collect();
        let contracts: Vec<_> = forms().iter().map(|form| json!({"name":form.0,"parameters":form.1})).collect();
        names.push("finish");
        let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"optional-worker","runtime":"php","task_queue":"test",
            "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
            "workflow_command_contracts":{"echo":{"signals":names,"signal_contracts":contracts,"updates":names,"update_validators":[],
                "update_contracts":contracts,"queries":names,"query_contracts":contracts}}})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        if !early {
            start(&app, "optional").await;
        }
        let task = poll(&app, "optional-worker", "workflow").await;
        let (status, body) = finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        for (name, _, accepted, refused) in forms() {
            for values in accepted {
                for route in ["signal", "update"] {
                    let (status, body) = send(&app, route, name, &values).await;
                    assert_eq!(status, StatusCode::ACCEPTED, "early {early}, {route} {name} {values:?}: {body}");
                }
                // Both keep the arguments as they were sent, without defaults.
                let run = request(&app, "GET", "/api/workflows/optional", json!({})).await.1;
                let history = run_history(&app, &json!("optional"), &run["run_id"]).await;
                for kind in ["SignalReceived", "UpdateAccepted"] {
                    let event = history.as_array().unwrap().iter().rev().find(|event| event["event_type"] == kind).unwrap();
                    let recorded = ValueCodec::new().unwrap().decode(event["payload"]["arguments"]["blob"].as_str()
                        .unwrap_or_else(|| panic!("{kind}: {event}"))).unwrap();
                    assert_eq!(recorded, Payload::Array(values.clone()), "{kind} {name}");
                }
            }
            for values in refused {
                for (route, reason) in [("signal", "invalid_signal_arguments"), ("update", "invalid_update_arguments"), ("query", "invalid_query_arguments")] {
                    let (status, body) = send(&app, route, name, &values).await;
                    assert_eq!((status, body["reason"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some(reason)),
                        "early {early}, {route} {name} {values:?}: {body}");
                }
            }
        }
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn a_signal_with_start_may_leave_out_a_defaulted_argument() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"optional-worker","runtime":"php","task_queue":"test",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"workflow_command_contracts":{"echo":{"signals":["approve"],
            "signal_contracts":[{"name":"approve","parameters":[parameter("level", json!("int"), Some(json!(0)), false, false)]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (values, expected) in [(vec![], StatusCode::CREATED), (vec![Payload::Long(5)], StatusCode::ACCEPTED),
        (vec![Payload::String("five".into())], StatusCode::UNPROCESSABLE_ENTITY)] {
        let (status, body) = request(&app, "POST", "/api/workflows/optional/signal-with-start/approve", json!({"workflow_type":"echo","task_queue":"test",
            "input":envelope(Payload::Array(vec![])),"signal_input":envelope(Payload::Array(values))})).await;
        assert_eq!(status, expected, "{body}");
    }
}
