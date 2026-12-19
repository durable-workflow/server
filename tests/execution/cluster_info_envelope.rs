use super::*;

// Server #1942: the published `cluster_info_envelope` schema
// (`durable-workflow.v2.cluster-info-envelope`) describes the envelope native
// serves. Each test boots a runtime, reads `GET /api/cluster/info` and checks
// the body against the checked-in schema, so a member added to the response
// without being added to the schema, or a required member the response stops
// sending, fails here.

const SPEC_DIR: &str = "resources/platform-protocol-specs";
const SCHEMA: &str = "cluster-info-envelope.schema.json";

/// Catalog artifacts the envelope refers to that another repository owns and
/// this checkout does not carry. The docs site checks those references; here a
/// value at such a reference is not checked, and no other reference may be
/// left unresolved.
const FOREIGN_ARTIFACTS: [&str; 1] = ["local-activity-runtime.schema.json"];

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

/// The keywords the validator below implements. A schema that uses any other
/// keyword fails, so a constraint is never ignored silently.
const KEYWORDS: [&str; 15] = [
    "type", "required", "properties", "additionalProperties", "items", "const", "enum", "pattern",
    "minLength", "minimum", "minItems", "uniqueItems", "$ref", "description", "title",
];

struct Schemas {
    root: std::path::PathBuf,
    documents: std::collections::HashMap<String, Value>,
}

impl Schemas {
    fn load() -> Self {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(SPEC_DIR);
        let mut schemas = Self { root, documents: std::collections::HashMap::new() };
        schemas.document(SCHEMA).expect("the envelope schema is checked in");
        schemas
    }

    fn envelope(&self) -> &Value {
        &self.documents[SCHEMA]
    }

    /// A sibling catalog artifact, or `None` for a foreign one.
    fn document(&mut self, file: &str) -> Option<Value> {
        if let Some(document) = self.documents.get(file) {
            return Some(document.clone());
        }
        let path = self.root.join(file);
        if !path.exists() {
            assert!(FOREIGN_ARTIFACTS.contains(&file), "{SCHEMA} refers to {file}, which is not in {SPEC_DIR}");
            return None;
        }
        let document: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        self.documents.insert(file.to_owned(), document.clone());
        Some(document)
    }

    /// Every way `value` breaks the schema at `pointer` in `file`.
    fn errors(&mut self, value: &Value) -> Vec<String> {
        let mut errors = Vec::new();
        let schema = self.envelope().clone();
        self.check(SCHEMA, &schema, value, "", &mut errors);
        errors
    }

    fn check(&mut self, file: &str, schema: &Value, value: &Value, at: &str, errors: &mut Vec<String>) {
        let schema = schema.as_object().unwrap_or_else(|| panic!("{file}: the schema for {at} is not an object"));
        for keyword in schema.keys() {
            let known = KEYWORDS.contains(&keyword.as_str())
                || keyword.starts_with("x-")
                || (at.is_empty() && file == SCHEMA && ["$schema", "$id"].contains(&keyword.as_str()));
            assert!(known, "{file}: the schema for {at} uses {keyword}, which this validator does not check");
        }
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let (target, pointer) = reference.split_once('#').unwrap_or((reference, ""));
            let target = if target.is_empty() { file.to_owned() } else { target.trim_start_matches("./").to_owned() };
            let Some(document) = self.document(&target) else { return };
            let resolved = document.pointer(pointer).unwrap_or_else(|| panic!("{file}: {reference} does not resolve")).clone();
            self.check(&target, &resolved, value, at, errors);
            return;
        }
        if let Some(types) = schema.get("type") {
            let types: Vec<&str> = match types {
                Value::String(name) => vec![name.as_str()],
                Value::Array(names) => names.iter().map(|name| name.as_str().unwrap()).collect(),
                _ => panic!("{file}: the type at {at} is not a name"),
            };
            if !types.iter().any(|name| has_type(name, value)) {
                errors.push(format!("{at}: {value} is not {}", types.join(" or ")));
                return;
            }
        }
        if let Some(expected) = schema.get("const").filter(|expected| *expected != value) {
            errors.push(format!("{at}: {value} is not {expected}"));
        }
        if let Some(allowed) = schema.get("enum").and_then(Value::as_array).filter(|allowed| !allowed.contains(value)) {
            errors.push(format!("{at}: {value} is not one of {}", Value::from(allowed.clone())));
        }
        if let Value::String(text) = value {
            if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
                if !regex_lite::Regex::new(pattern).unwrap().is_match(text) {
                    errors.push(format!("{at}: {text:?} does not match {pattern}"));
                }
            }
            if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64) {
                if (text.chars().count() as u64) < minimum {
                    errors.push(format!("{at}: {text:?} is shorter than {minimum}"));
                }
            }
        }
        if let (Value::Number(number), Some(minimum)) = (value, schema.get("minimum").and_then(Value::as_f64)) {
            if number.as_f64().unwrap() < minimum {
                errors.push(format!("{at}: {number} is below {minimum}"));
            }
        }
        if let Value::Array(items) = value {
            if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64) {
                if (items.len() as u64) < minimum {
                    errors.push(format!("{at}: has fewer than {minimum} items"));
                }
            }
            if schema.get("uniqueItems") == Some(&Value::Bool(true))
                && items.iter().enumerate().any(|(index, item)| items[..index].contains(item))
            {
                errors.push(format!("{at}: items are not unique"));
            }
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    self.check(file, item_schema, item, &format!("{at}/{index}"), errors);
                }
            }
        }
        if let Value::Object(members) = value {
            for name in schema.get("required").and_then(Value::as_array).into_iter().flatten() {
                let name = name.as_str().unwrap();
                if !members.contains_key(name) {
                    errors.push(format!("{at}/{name}: required, but missing"));
                }
            }
            let declared = schema.get("properties").and_then(Value::as_object);
            for (name, member) in members {
                let path = format!("{at}/{name}");
                match (declared.and_then(|declared| declared.get(name)), schema.get("additionalProperties")) {
                    (Some(member_schema), _) => self.check(file, member_schema, member, &path, errors),
                    (None, Some(Value::Bool(false))) => errors.push(format!("{path}: not allowed")),
                    (None, Some(extra @ Value::Object(_))) => self.check(file, extra, member, &path, errors),
                    (None, _) if file == SCHEMA && CLOSED_OBJECTS.contains(&at) => {
                        errors.push(format!("{path}: served, but not declared in {SCHEMA}"));
                    }
                    (None, _) => {}
                }
            }
        }
    }
}

fn has_type(name: &str, value: &Value) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        _ => panic!("unknown JSON Schema type {name}"),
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
    let app = durable_workflow_server::runtime::router(runtime.clone());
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
    let app = durable_workflow_server::runtime::router(runtime.clone());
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
    let app = durable_workflow_server::runtime::router(runtime.clone());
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
