//! Server 2.10.0 `WorkerController::register` admission: Laravel's request
//! rules, then the capability guards, in PHP's order. A passing request
//! continues to the store with the normalized capability manifest.
use super::laravel_rules::{self, Rule, Rule::*};
use super::{Result, RuntimeError};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

/// `WorkerProtocol::PORTABLE_WORKER_AFFINITY_CAPABILITIES`.
const AFFINITY: &[&str] = &["local_activities", "worker_sessions", "sticky_execution"];
/// `WorkerProtocol::PORTABLE_WORKER_AFFINITY_MINIMUM_PROTOCOL_VERSION`.
const AFFINITY_FLOOR: &str = "1.18";
const COOPERATIVE: &str = "cooperative_cancellation";
/// `CooperativeCancellationPolicy` and `PreparedLocalActivityPolicy`.
const COOPERATIVE_FLOOR: &str = "1.20";
const PREPARED: &str = "prepared_local_activities";
const PREPARED_GROUPS: &str = "prepared_local_activity_groups";
const PREPARED_POLICIES: &str = "prepared_local_activity_cancellation_policies";
const NEXUS_COOPERATIVE: &str = "nexus_cooperative_cancellation";
/// `WorkflowMetadataCapabilityPolicy::definitions`, in order.
const METADATA: &[(&str, &str)] = &[("memo_upserts", "1.14"), ("typed_search_attributes", "1.16")];
/// `MessageStreamsContract`.
const MESSAGE_STREAMS: (&str, &str) = ("message_streams", "1.15");
pub(super) const PARALLEL_GROUP_POLICIES: &str = "parallel_group_policies";
/// The version 1 policy names, in canonical order.
pub(super) const GROUP_POLICIES: &[&str] = &["propagate", "cancel_remaining", "settle"];

/// The first-party SDK names, then `java` and `external`, which registration
/// has always accepted, then the neutral name.
const RUNTIMES: &[&str] = &["go", "php", "python", "rust", "typescript", "java", "external", NEUTRAL_RUNTIME];
/// What a worker without a Durable Workflow SDK registers as (Server #1984).
/// Nothing keys behavior to it: SDK version ranges and the like stay with the
/// SDK names.
const NEUTRAL_RUNTIME: &str = "other";
/// The longest `runtime_detail`, in characters.
const RUNTIME_DETAIL_CHARS: i64 = 128;

/// Workers author `runtime_detail` freely and operators read it in terminals
/// and browsers, so text that could restyle or reorder what surrounds it is
/// refused: control characters, line separators, and the invisible and
/// bidirectional format characters.
fn displayable(text: &str) -> bool {
    !text.chars().any(|character| {
        character.is_control()
            || matches!(character, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
    })
}

/// `worker_protocol.worker_runtimes` in cluster info: what a registration's
/// `runtime` and `runtime_detail` may hold.
pub(super) fn worker_runtimes() -> Value {
    json!({"accepted": RUNTIMES, "neutral": NEUTRAL_RUNTIME, "runtime_detail": {"max_characters": RUNTIME_DETAIL_CHARS}})
}

/// The first releases that end a condition wait themselves
/// (`condition_waits.rs`). An older worker expects the Server to end it after
/// each signal. `cluster_info` announces the same versions.
pub(super) const MINIMUM_SDKS: [(&str, &str, &str); 5] = [
    ("go", "Go", "1.27.0"), ("php", "PHP", "3.70.0"), ("python", "Python", "2.64.0"),
    ("rust", "Rust", "6.17.0"), ("typescript", "TypeScript", "0.7.0"),
];

/// The refusal of a worker whose SDK can't complete a task here. A version
/// that doesn't come from one of these SDKs, or isn't a release number, passes.
/// So does 0.0.0, with or without a suffix: an SDK used from its source.
fn sdk_too_old(sdk_version: Option<&str>) -> Option<Value> {
    let (name, version) = sdk_version?.trim().strip_prefix("durable-workflow-")?.split_once('/')?;
    let (_, language, minimum) = MINIMUM_SDKS.iter().find(|(runtime, ..)| *runtime == name)?;
    let release = version.split('.').take(2).filter(|part| part.parse::<u64>().is_ok()).count() == 2
        && version.split(['-', '+']).next() != Some("0.0.0");
    (release && !at_least(Some(version), minimum)).then(|| json!({
        "reason": "worker_sdk_too_old",
        "message": format!("{language} SDK {version} can't complete tasks on this Server. Upgrade to {minimum} or later."),
        "sdk_version": sdk_version, "minimum_sdk_version": minimum,
    }))
}

/// Whether a registration is from the previous release and wouldn't be admitted
/// now. Its worker is still polling when the Server is upgraded first. It gets
/// no workflow task, and registering again tells it why.
pub(super) fn outdated<DB: super::backend::Backend>(registration: &DB::Row) -> Result<bool> {
    Ok(sdk_too_old(DB::optional_string(registration, "sdk_version")?.as_deref()).is_some())
}

const MANIFEST_REQUIRED: &[Rule] = &[Required, Array, RequiredArrayKeys(AFFINITY)];
const MANIFEST_NULLABLE: &[Rule] = &[Nullable, Array, RequiredArrayKeys(AFFINITY)];

/// The request rules, with the manifest required from protocol 1.18
/// (`WorkerProtocol::portableWorkerAffinitySupported`).
fn rules(manifest: &'static [Rule]) -> Vec<(&'static str, &'static [Rule])> {
    vec![
        ("worker_id", &[Nullable, String, Max(255)]),
        ("task_queue", &[Required, String, Max(255)]),
        ("runtime", &[Required, String, In(RUNTIMES)]),
        ("runtime_detail", &[Nullable, String, Max(RUNTIME_DETAIL_CHARS), Pattern(displayable)]),
        ("sdk_version", &[Nullable, String, Max(64)]),
        ("build_id", &[Nullable, String, Max(255)]),
        ("supported_workflow_types", &[Nullable, Array]),
        ("supported_workflow_types.*", &[String]),
        ("workflow_definition_fingerprints", &[Nullable, Array]),
        ("workflow_definition_fingerprints.*", &[String, Max(255)]),
        ("workflow_command_contracts", &[Nullable, Array]),
        ("supported_activity_types", &[Nullable, Array]),
        ("supported_activity_types.*", &[String]),
        ("capabilities", &[Nullable, Array]),
        ("capabilities.*", &[String, Max(255)]),
        ("capability_manifest", manifest),
        ("capability_manifest.*", &[Array]),
        ("capability_manifest.*.supported", &[Required, Boolean]),
        ("capability_manifest.*.minimum_protocol_version", &[Required, String, Max(32)]),
        ("capability_manifest.*.implementation", &[Nullable, String, Max(255)]),
        ("capability_manifest.*.reason", &[Nullable, String, Max(255)]),
        ("max_concurrent_workflow_tasks", &[Nullable, Integer, Min(0)]),
        ("max_concurrent_activity_tasks", &[Nullable, Integer, Min(0)]),
        ("max_concurrent_query_tasks", &[Nullable, Integer, Min(0)]),
        ("max_concurrent_worker_sessions", &[Nullable, Integer, Min(1)]),
        ("task_slots", &[Nullable, Array]),
        ("task_slots.workflow_available", &[Nullable, Integer, Min(0)]),
        ("task_slots.activity_available", &[Nullable, Integer, Min(0)]),
        ("task_slots.query_available", &[Nullable, Integer, Min(0)]),
        ("task_slots.session_available", &[Nullable, Integer, Min(0)]),
        ("process_metrics", &[Nullable, Array]),
        ("process_metrics.cpu_percent", &[Nullable, Numeric, Min(0)]),
        ("process_metrics.memory_bytes", &[Nullable, Integer, Min(0)]),
        ("process_metrics.process_uptime_seconds", &[Nullable, Integer, Min(0)]),
        ("process_metrics.process_id", &[Nullable, Integer, Min(0)]),
        ("process_metrics.host", &[Nullable, String, Max(255)]),
        ("process_metrics.process_started_at", &[Nullable, String, Max(64)]),
        ("heartbeat_interval_seconds", &[Nullable, Integer, Min(1), Max(3600)]),
    ]
}

/// PHP's `version_compare($version, $minimum, '>=')` on dotted numbers;
/// a missing version meets nothing (`WorkerProtocol::versionMeetsMinimum`).
pub(super) fn at_least(version: Option<&str>, minimum: &str) -> bool {
    let parts = |text: &str| -> Vec<u64> { text.trim().split('.').map(|part| part.parse().unwrap_or(0)).collect() };
    let Some(version) = version.filter(|version| !version.trim().is_empty()) else {
        return false;
    };
    let (version, minimum) = (parts(version), parts(minimum));
    let length = version.len().max(minimum.len());
    let padded = |list: &[u64]| (0..length).map(|index| list.get(index).copied().unwrap_or(0)).collect::<Vec<_>>();
    padded(&version) >= padded(&minimum)
}

fn refused(mut response: Value) -> RuntimeError {
    response["registered"] = json!(false);
    RuntimeError::Protocol { status: StatusCode::CONFLICT, response }
}

/// The registration's flat capabilities, as PHP's `nonEmptyStringArray`.
fn capabilities(body: &Value) -> Vec<&str> {
    body["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|capability| !capability.is_empty())
        .collect()
}

fn invalid_group_capability() -> RuntimeError {
    refused(json!({"reason": "invalid_parallel_group_policy_capability", "capability": PARALLEL_GROUP_POLICIES}))
}

fn group_policy_descriptor(body: &Value) -> Result<Option<Value>> {
    if body.get(PARALLEL_GROUP_POLICIES).is_some() {
        return Err(invalid_group_capability());
    }
    let advertised = capabilities(body).contains(&PARALLEL_GROUP_POLICIES);
    let entry = match (advertised, body["capability_manifest"].get(PARALLEL_GROUP_POLICIES)) {
        (false, None) => return Ok(None),
        (true, Some(entry)) => entry,
        _ => return Err(invalid_group_capability()),
    };
    if !entry.as_object().is_some_and(|fields| fields.len() == 3)
        || entry["supported"] != Value::Bool(true)
        || entry["version"].as_i64() != Some(1)
    {
        return Err(invalid_group_capability());
    }
    let policies = entry["policies"]
        .as_array()
        .filter(|policies| !policies.is_empty())
        .ok_or_else(invalid_group_capability)?;
    let mut requested = Vec::new();
    for policy in policies {
        let policy = policy.as_str()
            .filter(|policy| GROUP_POLICIES.contains(policy))
            .ok_or_else(invalid_group_capability)?;
        if requested.contains(&policy) {
            return Err(invalid_group_capability());
        }
        requested.push(policy);
    }
    let canonical: Vec<_> = GROUP_POLICIES.iter().copied()
        .filter(|policy| requested.contains(policy))
        .collect();
    Ok(Some(json!({"supported": true, "version": 1, "policies": canonical})))
}

pub(super) fn normalize_registration(raw: &Value, version: &str) -> Result<Value> {
    let group_policies = group_policy_descriptor(raw)?;
    let mut body = laravel_rules::normalize(raw);
    if group_policies.is_none() && capabilities(&body).contains(&PARALLEL_GROUP_POLICIES) {
        return Err(invalid_group_capability());
    }
    // The versioned descriptor has a different contract from the affinity entries.
    if group_policies.is_some()
        && let Some(entries) = body.get_mut("capability_manifest").and_then(Value::as_object_mut)
    {
        entries.shift_remove(PARALLEL_GROUP_POLICIES);
        if entries.is_empty() {
            body["capability_manifest"] = Value::Null;
        }
    }
    default_unsupported_affinity_floors(&mut body);
    admit(&body, Some(version))?;
    let mut manifest = manifest(&body);
    if version == super::WORKER_PROTOCOL_VERSION
        && super::continuations::target_build_registration(&body["capability_manifest"])
    {
        let capability = super::continuations::TARGET_BUILD_CAPABILITY;
        manifest[capability] = body["capability_manifest"][capability].clone();
    }
    if let Some(group_policies) = group_policies {
        manifest[PARALLEL_GROUP_POLICIES] = group_policies;
    }
    body["capability_manifest"] = manifest;
    Ok(body)
}

/// Keep the stored manifest shape when a worker omits an unused floor.
fn default_unsupported_affinity_floors(body: &mut Value) {
    let Some(entries) = body.get_mut("capability_manifest").and_then(Value::as_object_mut) else {
        return;
    };
    for capability in AFFINITY {
        let Some(entry) = entries.get_mut(*capability).and_then(Value::as_object_mut) else {
            continue;
        };
        let unsupported = match entry.get("supported") {
            Some(Value::Bool(false)) => true,
            Some(Value::Number(number)) => number.as_i64() == Some(0),
            Some(Value::String(text)) => text == "0",
            _ => false,
        };
        if unsupported {
            entry.entry("minimum_protocol_version").or_insert_with(|| json!(AFFINITY_FLOOR));
        }
    }
}

/// `portableWorkerCapabilityManifest`: the three affinity entries that are
/// arrays, with `supported` and a trimmed floor, plus non-empty
/// `implementation` and `reason`.
fn manifest(body: &Value) -> Value {
    let mut normalized = Map::new();
    for capability in AFFINITY {
        let Some(entry) = body["capability_manifest"].get(*capability).filter(|entry| entry.is_object()) else {
            continue;
        };
        let supported = match &entry["supported"] {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
            Value::String(text) => !text.is_empty() && text != "0",
            _ => false,
        };
        let floor = match &entry["minimum_protocol_version"] {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(number) => number.to_string(),
            _ => std::string::String::new(),
        };
        let mut item = json!({"supported": supported, "minimum_protocol_version": floor});
        for field in ["implementation", "reason"] {
            if let Some(text) = entry[field].as_str().map(str::trim).filter(|text| !text.is_empty()) {
                item[field] = json!(text);
            }
        }
        normalized.insert((*capability).to_owned(), item);
    }
    // Server #1201: a worker's timeout-cleanup entry is kept as sent, with a
    // strict boolean and an integer version, so admission can read it.
    if let Some(entry) = body["capability_manifest"].get(super::timeout_cleanup::CAPABILITY).filter(|entry| entry.is_object()) {
        let mut item = json!({"supported": entry["supported"] == Value::Bool(true)});
        if let Some(floor) = entry["minimum_protocol_version"].as_str().map(str::trim).filter(|text| !text.is_empty()) {
            item["minimum_protocol_version"] = json!(floor);
        }
        if let Some(version) = entry["version"].as_i64() {
            item["version"] = json!(version);
        }
        normalized.insert(super::timeout_cleanup::CAPABILITY.to_owned(), item);
    }
    Value::Object(normalized)
}

/// The admission checks before any registration state is read. `body` is
/// the request after Laravel's trimming; `version` is the request's
/// worker protocol header.
fn admit(body: &Value, version: Option<&str>) -> Result<()> {
    let manifest_rule = if at_least(Some(version.unwrap_or(super::WORKER_PROTOCOL_VERSION)), AFFINITY_FLOOR) {
        MANIFEST_REQUIRED
    } else {
        MANIFEST_NULLABLE
    };
    laravel_rules::validate(body, &rules(manifest_rule))?;
    if let Some(refusal) = sdk_too_old(body["sdk_version"].as_str())
    {
        return Err(refused(refusal));
    }
    let flags = capabilities(body);
    let has = |capability: &str| flags.contains(&capability);
    let cooperative = has(COOPERATIVE) && at_least(version, COOPERATIVE_FLOOR);
    let requested = json!(version);
    let pair = json!([COOPERATIVE, PREPARED]);
    if has(PREPARED_POLICIES) && !(cooperative && has(PREPARED) && has(PREPARED_POLICIES)) {
        return Err(refused(json!({"reason": "prepared_local_activity_cancellation_policy_capability_mismatch",
            "required_capabilities": pair, "minimum_protocol_version": COOPERATIVE_FLOOR, "requested_version": requested})));
    }
    if has(PREPARED_GROUPS) && (!has(PREPARED) || !cooperative) {
        return Err(refused(json!({"reason": "prepared_local_activity_group_capability_mismatch",
            "required_capabilities": pair, "minimum_protocol_version": COOPERATIVE_FLOOR, "requested_version": requested})));
    }
    if has(PREPARED) && !cooperative {
        return Err(refused(json!({"reason": "prepared_local_activity_capability_mismatch",
            "required_capability": COOPERATIVE, "minimum_protocol_version": COOPERATIVE_FLOOR, "requested_version": requested})));
    }
    if has(NEXUS_COOPERATIVE) && !cooperative {
        return Err(refused(json!({"reason": "nexus_cooperative_cancellation_capability_mismatch",
            "required_capabilities": [COOPERATIVE, NEXUS_COOPERATIVE], "minimum_protocol_version": COOPERATIVE_FLOOR,
            "requested_version": requested})));
    }
    if has(COOPERATIVE) && !cooperative {
        return Err(refused(json!({"reason": "cooperative_cancellation_protocol_mismatch",
            "minimum_protocol_version": COOPERATIVE_FLOOR, "requested_version": requested})));
    }
    // `guardPortableWorkerCapabilityManifest`: the structured flag and the
    // flat capability agree, and an advertised capability meets its floor.
    let normalized = manifest(body);
    for capability in AFFINITY {
        let advertised = has(capability);
        let entry = normalized.get(*capability);
        if entry.is_none() && !advertised {
            continue;
        }
        if entry.is_none_or(|entry| entry["supported"].as_bool() != Some(advertised)) {
            return Err(refused(json!({"reason": "worker_capability_manifest_mismatch", "capability": capability,
                "requested_version": requested, "minimum_protocol_version": AFFINITY_FLOOR,
                "remediation": "Keep the structured supported flag and the flat routing capability in exact agreement."})));
        }
        let floor = entry.and_then(|entry| entry["minimum_protocol_version"].as_str()).unwrap_or_default();
        // An opted-out worker can name an older protocol as its unused floor.
        let unsupported_with_worker_version = !advertised && floor.split_once('.').is_some_and(|(major, minor)| {
            major == "1" && minor.bytes().all(|byte| byte.is_ascii_digit()) && minor.parse::<u64>().is_ok()
        });
        if !unsupported_with_worker_version
            && (!at_least(Some(floor), AFFINITY_FLOOR) || (advertised && !at_least(version, floor)))
        {
            return Err(refused(json!({"reason": "worker_capability_protocol_floor_mismatch", "capability": capability,
                "requested_version": requested, "minimum_protocol_version": AFFINITY_FLOOR,
                "remediation": format!("Advertise {capability} only from a worker targeting protocol {AFFINITY_FLOOR} or newer.")})));
        }
    }
    if let Some((capability, minimum)) =
        METADATA.iter().find(|(capability, minimum)| has(capability) && !at_least(version, minimum))
    {
        return Err(refused(json!({"reason": "workflow_metadata_capability_protocol_mismatch",
            "capability": capability, "requested_version": requested, "minimum_protocol_version": minimum,
            "remediation": format!("Advertise {capability} only while sending worker protocol {minimum} or newer.")})));
    }
    let (streams, minimum) = MESSAGE_STREAMS;
    if has(streams) && !at_least(version, minimum) {
        return Err(refused(json!({"reason": "message_streams_unavailable", "requested_version": requested,
            "minimum_protocol_version": minimum,
            "remediation": format!("Advertise message_streams only while sending worker protocol {minimum} or newer.")})));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_versions_compare_like_php() {
        assert!(at_least(Some("1.20"), "1.18"));
        assert!(at_least(Some("1.18"), "1.18"));
        assert!(!at_least(Some("1.9"), "1.18"));
        assert!(at_least(Some("2.0"), "1.20"));
        assert!(!at_least(None, "1.0"));
    }

    #[test]
    fn a_released_sdk_that_expects_the_server_to_end_its_waits_is_too_old() {
        for (version, message) in [
            ("durable-workflow-go/1.26.0", "Go SDK 1.26.0 can't complete tasks on this Server. Upgrade to 1.27.0 or later."),
            ("durable-workflow-php/3.69.1", "PHP SDK 3.69.1 can't complete tasks on this Server. Upgrade to 3.70.0 or later."),
            ("durable-workflow-typescript/0.6.2", "TypeScript SDK 0.6.2 can't complete tasks on this Server. Upgrade to 0.7.0 or later."),
            ("durable-workflow-typescript/0.0.1", "TypeScript SDK 0.0.1 can't complete tasks on this Server. Upgrade to 0.7.0 or later."),
        ] {
            assert_eq!(sdk_too_old(Some(version)).unwrap()["message"], message);
        }
        for version in [None, Some(""), Some("durable-workflow-php/3.70.0"), Some("durable-workflow-python/2.64.0rc1"),
            Some("durable-workflow-rust/6.18.0"), Some("durable-workflow-php/source-development"), Some("durable-workflow-python/unknown"),
            Some("durable-workflow-go/0.0.0+unknown"), Some("durable-workflow-typescript/0.0.0"), Some("durable-workflow-rust/0.0.0-dev"),
            Some("durable-workflow-php"), Some("2.0.0"), Some("my-worker/1.0.0")] {
            assert!(sdk_too_old(version).is_none(), "{version:?}");
        }
    }

    #[test]
    fn runtime_detail_refuses_text_that_changes_how_its_surroundings_read() {
        for text in ["bash 5.2, curl 8.5 & jq 1.7", "Elixir λ", "<script>alert(1)</script>", "日本語 🐚"] {
            assert!(displayable(text), "{text:?}");
        }
        for text in ["a\nb", "a\tb", "\u{1b}[31mred", "a\u{85}b", "a\u{9b}31m", "a\u{202e}b", "a\u{2066}b", "a\u{200b}b", "a\u{2028}b", "a\u{e0041}b"] {
            assert!(!displayable(text), "{text:?}");
        }
    }

    #[test]
    fn the_manifest_keeps_the_affinity_entries_that_are_arrays() {
        let body = json!({"capability_manifest": {
            "local_activities": {"supported": 1, "minimum_protocol_version": " 1.18 ", "implementation": " sdk ", "reason": ""},
            "worker_sessions": "unsupported",
            "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"},
            "other": {"supported": true, "minimum_protocol_version": "1.18"}}});
        assert_eq!(manifest(&body), json!({
            "local_activities": {"supported": true, "minimum_protocol_version": "1.18", "implementation": "sdk"},
            "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"}}));
    }
}
