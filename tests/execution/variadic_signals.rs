use super::*;

#[tokio::test]
async fn variadic_signal_arguments_preserve_values_and_refuse_invalid_tails() {
    let tail = |position: usize, kind: Value, nullable: bool| {
        json!({"name":"args","position":position,"type":kind,"required":false,
            "variadic":true,"default_available":false,"default":null,"allows_null":nullable})
    };
    let prefix = json!({"name":"label","position":0,"type":"string","required":true,
        "variadic":false,"default_available":false,"allows_null":false});
    let label = Payload::String("prefix λ".into());
    let map = Payload::Map(std::collections::BTreeMap::from([(
        "message".into(),
        Payload::String("variadic λ".into()),
    )]));
    for (parameters, accepted, rejected, reason) in [
        (
            json!([tail(0, Value::Null, true)]),
            vec![
                vec![],
                vec![Payload::Null, Payload::Long(9007199254740993), map.clone()],
            ],
            vec![],
            "invalid_signal_arguments",
        ),
        (
            json!([prefix.clone(), tail(1, json!("int"), false)]),
            vec![
                vec![label.clone()],
                vec![
                    label.clone(),
                    Payload::Long(9007199254740993),
                    Payload::Long(-9),
                ],
            ],
            vec![
                vec![],
                vec![Payload::Long(1)],
                vec![label.clone(), Payload::Null],
                vec![label.clone(), Payload::Boolean(true)],
                vec![
                    label.clone(),
                    Payload::Long(1),
                    Payload::String("wrong tail".into()),
                ],
            ],
            "invalid_signal_arguments",
        ),
        (
            json!([tail(0, json!("float"), false)]),
            vec![
                vec![],
                vec![Payload::Long(9007199254740993), Payload::Double(1.25)],
            ],
            vec![
                vec![Payload::Null],
                vec![Payload::Boolean(false)],
                vec![Payload::String("1.25".into())],
            ],
            "invalid_signal_arguments",
        ),
        (
            json!([tail(0, Value::Null, false)]),
            vec![vec![map]],
            vec![vec![Payload::Null], vec![label.clone(), Payload::Null]],
            "invalid_signal_arguments",
        ),
        (
            json!([tail(0, Value::Null, true), prefix]),
            vec![],
            vec![vec![], vec![Payload::Long(1)]],
            "unsupported_signal_contract",
        ),
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let registered = request(
            &app,
            "POST",
            "/api/worker/register",
            json!({"worker_id":"variadic-worker","runtime":"rust","task_queue":"test",
                "supported_workflow_types":["echo"],"supported_activity_types":[],
                "workflow_command_contracts":{"echo":{"signals":["payload"],
                    "signal_contracts":[{"name":"payload","parameters":parameters}]}}}),
        )
        .await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        let started = start(&app, "variadic-signal-run").await;
        // Keep the original workflow task leased: accepted signals are buffered,
        // while refused argument lists must add no command/history mutation.
        let _task = poll(&app, "variadic-worker", "workflow").await;
        let path = "/api/workflows/variadic-signal-run/signal/payload";
        for values in rejected {
            let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let response = request(
                &app,
                "POST",
                path,
                json!({"input":envelope(Payload::Array(values))}),
            )
            .await;
            assert_eq!(
                response.0,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{}",
                response.1
            );
            assert_eq!(response.1["reason"], reason);
            assert_eq!(
                run_history(&app, &started["workflow_id"], &started["run_id"]).await,
                before
            );
        }
        for values in accepted {
            let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let expected = Payload::Array(values);
            let response = request(
                &app,
                "POST",
                path,
                json!({"input":envelope(expected.clone())}),
            )
            .await;
            assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.1);
            let after = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let events = after.as_array().unwrap();
            assert_eq!(events.len(), before.as_array().unwrap().len() + 1);
            assert_eq!(
                &events[..events.len() - 1],
                before.as_array().unwrap().as_slice()
            );
            let event = events.last().unwrap();
            assert_eq!(event["event_type"], "SignalReceived");
            assert_eq!(
                event["payload"]["workflow_command_id"],
                response.1["command_id"]
            );
            assert_eq!(
                ValueCodec::new()
                    .unwrap()
                    .decode(event["payload"]["arguments"]["blob"].as_str().unwrap())
                    .unwrap(),
                expected
            );
        }
        runtime.close().await;
        database.remove().await;
    }
}
