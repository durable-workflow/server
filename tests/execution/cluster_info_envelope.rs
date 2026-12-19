use super::*;

// Server #1942: the published `cluster_info_envelope` schema
// (`durable-workflow.v2.cluster-info-envelope`) describes the envelope native
// serves. Each test boots a runtime, reads `GET /api/cluster/info` and checks
// the body against the checked-in schema, so a member added to the response
// without being added to the schema, or a required member the response stops
// sending, fails here.

use published_schemas::{Specs, Strictness};

const SCHEMA: &str = "cluster-info-envelope.schema.json";

/// Objects whose every member the schema must declare. The other objects in the
/// envelope are open maps (`capabilities`, `worker_protocol.server_capabilities`)
/// or nested manifests that are normative under their own schema ids.
const CLOSED_OBJECTS: [&str; 10] = [
    "",
    "/namespace",
    "/discovery",
    "/limits",
    "/structural_limits",
    "/client_compatibility",
    "/control_plane",
    "/worker_protocol",
    "/worker_protocol/negotiation",
    "/namespace/external_payload_storage",
];

/// Members of the retired PHP Server envelope that the schema keeps as optional
/// because the CLI's `server:info` still renders them when a server sends them.
/// Native sends none of them.
const PHP_MEMBERS_KEPT_FOR_THE_CLI: [&str; 3] = ["worker_fleet", "topology", "coordination_health"];

/// The checks below use the shared validator in `published_schemas`, which
/// every exchange in this suite also goes through. This file adds closed
/// objects on top: `additionalProperties` is `true`, so it requires every
/// served member to be declared.
struct Schemas;

impl Schemas {
    fn load() -> Self {
        Self
    }

    fn envelope(&self) -> &'static Value {
        Specs::get().document(SCHEMA)
    }

    fn errors(&mut self, value: &Value) -> Vec<String> {
        Specs::get().errors_with(SCHEMA, self.envelope(), value, &Strictness { file: SCHEMA, closed: &CLOSED_OBJECTS })
    }
}

async fn cluster_info(app: &Router, namespace: &str) -> Value {
    let (status, body) = namespaces::scoped(app, namespace, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn assert_valid(schemas: &mut Schemas, body: &Value, case: &str) {
    let errors = schemas.errors(body);
    assert!(errors.is_empty(), "{case}: GET /api/cluster/info does not match {SCHEMA}:\n{}", errors.join("\n"));
}

#[tokio::test]
async fn cluster_info_matches_the_published_envelope_schema() {
    let mut schemas = Schemas::load();
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = published_schemas::checked(durable_workflow_server::runtime::router(runtime.clone()));
    let served = cluster_info(&app, "default").await;
    assert_valid(&mut schemas, &served, "default configuration");
    assert_eq!(served["namespace"]["exists"], true, "{}", served["namespace"]);
    // A namespace that does not exist still answers, with null policy fields.
    let missing = cluster_info(&app, "not-created").await;
    assert_valid(&mut schemas, &missing, "a namespace that does not exist");
    assert_eq!(missing["namespace"]["exists"], false, "{}", missing["namespace"]);
    runtime.close().await;

    // Every optional member native can serve, on at once.
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_group_input_rollout()
        .with_avro_json_activity_poll(true)
        .with_avro_json_signal_input(true)
        .with_avro_json_selected_run_signal_input(true)
        .with_avro_json_signal_with_start_input(true)
        .with_avro_json_update_input(true)
        .with_avro_json_message_stream_input(true)
        .with_avro_json_activity_worker_input(true)
        .with_avro_json_workflow_worker_input(true)
        .with_avro_json_workflow_task_responses(true)
        .with_activity_failure_causes(true)
        .with_observability_context(true);
    let app = published_schemas::checked(durable_workflow_server::runtime::router(runtime.clone()));
    let everything = cluster_info(&app, "default").await;
    assert_valid(&mut schemas, &everything, "every optional member enabled");
    for member in ["avro_json_signal_input_v1", "avro_json_workflow_worker_input_v1"] {
        assert!(everything["capabilities"].get(member).is_some(), "{member}: {}", everything["capabilities"]);
    }
    let workers = &everything["worker_protocol"]["server_capabilities"];
    for member in ["activity_failure_cause_chain", "observability_context", "worker_sessions", "local_activities"] {
        assert!(workers.get(member).is_some(), "{member}: {workers}");
    }
    runtime.close().await;
    database.remove().await;

    // The schema declares only what native serves, plus the retired PHP
    // members the CLI still reads, which native never sends.
    let envelope = schemas.envelope();
    let required: Vec<&str> = envelope["required"].as_array().unwrap().iter().map(|name| name.as_str().unwrap()).collect();
    for (name, member) in envelope["properties"].as_object().unwrap() {
        if PHP_MEMBERS_KEPT_FOR_THE_CLI.contains(&name.as_str()) {
            assert!(!required.contains(&name.as_str()), "{name} is optional");
            assert!(served.get(name).is_none() && everything.get(name).is_none(), "native does not send {name}");
            let described = member["description"].as_str().unwrap();
            assert!(described.starts_with("Optional and not published by the native Server"), "{name}: {described}");
        } else {
            assert!(required.contains(&name.as_str()), "{SCHEMA} declares {name}, which native does not always serve");
        }
    }
    let mut served_members: Vec<&str> = served.as_object().unwrap().keys().map(String::as_str).collect();
    let mut required_members = required.clone();
    served_members.sort_unstable();
    required_members.sort_unstable();
    assert_eq!(served_members, required_members, "native serves exactly the required members");
}

/// The check above fails when the response and the schema drift apart.
#[tokio::test]
async fn the_envelope_check_refuses_a_drifted_response() {
    let mut schemas = Schemas::load();
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = published_schemas::checked(durable_workflow_server::runtime::router(runtime.clone()));
    let served = cluster_info(&app, "default").await;
    runtime.close().await;
    database.remove().await;
    assert_valid(&mut schemas, &served, "default configuration");

    let drifted = |change: &dyn Fn(&mut Value)| {
        let mut body = served.clone();
        change(&mut body);
        body
    };
    let cases: [(&str, Value, &str); 8] = [
        ("an undeclared member", drifted(&|body| body["new_manifest"] = json!({})),
            "/new_manifest: served, but not declared"),
        ("an undeclared negotiation member", drifted(&|body| body["worker_protocol"]["negotiation"]["new_rule"] = json!(1)),
            "/worker_protocol/negotiation/new_rule: served, but not declared"),
        ("a removed required member", drifted(&|body| { body.as_object_mut().unwrap().remove("native_unqualified"); }),
            "/native_unqualified: required, but missing"),
        ("a removed nested required member",
            drifted(&|body| { body["worker_protocol"].as_object_mut().unwrap().remove("negotiation"); }),
            "/worker_protocol/negotiation: required, but missing"),
        ("an integer control-plane version", drifted(&|body| body["control_plane"]["version"] = json!(2)),
            "/control_plane/version: 2 is not string"),
        ("a malformed worker protocol version", drifted(&|body| body["worker_protocol"]["version"] = json!("1")),
            "/worker_protocol/version: \"1\" does not match"),
        ("another payload codec", drifted(&|body| body["payload_codec"] = json!("json")),
            "/payload_codec: \"json\" is not \"avro\""),
        ("too few worker session verbs",
            drifted(&|body| body["worker_protocol"]["server_capabilities"]["worker_session_verbs"] = json!(["create"])),
            "/worker_protocol/server_capabilities/worker_session_verbs: has fewer than 3 items"),
    ];
    for (case, body, expected) in cases {
        let errors = schemas.errors(&body);
        assert!(errors.iter().any(|error| error.starts_with(expected)), "{case}: expected {expected:?}, got {errors:?}");
    }
}
