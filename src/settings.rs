//! The Server's settings: every `DW_*` environment variable it reads, with
//! the values each one takes.
//!
//! [`check`] runs at startup. It refuses a value that is not of the setting's
//! kind, and names every `DW_*` variable that isn't a setting, which is
//! usually a typo. The code that uses a setting then reads it with [`text`],
//! [`flag`] or [`integer`] and says what an unset one means. A blank value
//! means unset everywhere.

use std::env;

/// What a setting's value must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Any text.
    Text,
    /// `true`, `1`, `yes`, `on`, `false`, `0`, `no` or `off`, in any case.
    Flag,
    /// A whole number in this range.
    Integer(i64, i64),
    /// A JSON object.
    Object,
    /// Read and checked by the part of the Server that uses it, whose own
    /// message says what is wrong.
    Checked,
}

use Kind::{Checked, Flag, Integer, Object, Text};

const ANY: i64 = i64::MAX;

/// Every setting. `docs/server-reference.md` describes them.
pub const SETTINGS: &[(&str, Kind)] = &[
    ("DW_ACTIVITY_FAILURE_CAUSES_ENABLED", Flag),
    ("DW_ACTIVITY_TASK_TIMEOUT", Integer(1, 86_400)),
    ("DW_ADMIN_TOKEN", Checked),
    ("DW_ASYNC_RUN_SUMMARY", Flag),
    ("DW_AUTH_DRIVER", Checked),
    ("DW_AUTH_FAILURE_LIMIT", Checked),
    ("DW_AUTH_FAILURE_LOG_CLIENT_IP", Checked),
    ("DW_AUTH_FAILURE_WINDOW_SECONDS", Checked),
    ("DW_AUTH_NEGATIVE_CACHE_TTL_SECONDS", Checked),
    ("DW_AUTH_TOKEN", Checked),
    ("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED", Flag),
    ("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED", Flag),
    ("DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED", Flag),
    ("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED", Flag),
    ("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED", Flag),
    ("DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED", Flag),
    ("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED", Flag),
    ("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED", Flag),
    ("DW_AVRO_JSON_UPDATE_INPUT_ENABLED", Flag),
    ("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED", Flag),
    ("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED", Flag),
    ("DW_BIND_ADDRESS", Checked),
    ("DW_COMPRESSION_ENABLED", Flag),
    ("DW_ENV_AUDIT_STRICT", Flag),
    ("DW_EXPIRED_WORKFLOW_TASK_RECOVERY_SCAN_LIMIT", Integer(1, ANY)),
    ("DW_EXTERNAL_PAYLOAD_COMPLETION_MAX_BYTES", Integer(1, ANY)),
    ("DW_EXTERNAL_PAYLOAD_HARD_MAX_BYTES_PER_NAMESPACE", Integer(0, ANY)),
    ("DW_EXTERNAL_PAYLOAD_HARD_MAX_OBJECTS_PER_NAMESPACE", Integer(0, ANY)),
    ("DW_EXTERNAL_PAYLOAD_MAX_BYTES", Integer(1, ANY)),
    ("DW_EXTERNAL_PAYLOAD_MAX_BYTES_PER_NAMESPACE", Integer(0, ANY)),
    ("DW_EXTERNAL_PAYLOAD_MAX_OBJECTS_PER_NAMESPACE", Integer(0, ANY)),
    ("DW_EXTERNAL_PAYLOAD_NAMESPACE_OVERRIDES", Object),
    ("DW_EXTERNAL_PAYLOAD_REQUEST_TIMEOUT", Integer(1, ANY)),
    ("DW_EXTERNAL_PAYLOAD_UPLOAD_EXPIRY", Integer(1, ANY)),
    ("DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING", Flag),
    ("DW_HISTORY_PAGE_SIZE_DEFAULT", Integer(1, 1000)),
    ("DW_HISTORY_PAGE_SIZE_MAX", Integer(1, 1000)),
    ("DW_HISTORY_RETENTION_DAYS", Integer(1, 365)),
    ("DW_HTTP_ACCESS_LOG", Flag),
    ("DW_HTTP_BODY_READ_TIMEOUT_SECONDS", Integer(1, ANY)),
    ("DW_HTTP_HEADER_READ_TIMEOUT_SECONDS", Integer(1, ANY)),
    ("DW_INVOCABLE_CARRIERS_PATH", Checked),
    ("DW_MAX_MEMO_BYTES", Integer(0, ANY)),
    ("DW_MAX_PAYLOAD_BYTES", Integer(1, ANY)),
    ("DW_MAX_PENDING_ACTIVITIES", Integer(0, ANY)),
    ("DW_MAX_PENDING_CHILDREN", Integer(0, ANY)),
    ("DW_MAX_SEARCH_ATTRIBUTES", Integer(0, ANY)),
    ("DW_MAX_SEARCH_ATTRIBUTE_KEY_LENGTH", Integer(0, ANY)),
    ("DW_MAX_SEARCH_ATTRIBUTE_VALUE_BYTES", Integer(0, ANY)),
    ("DW_METRICS_TOKEN", Checked),
    ("DW_MYSQL_GROUP_COMMIT", Flag),
    ("DW_NATIVE_DB_STATEMENT_CACHE_CAPACITY", Checked),
    ("DW_NATIVE_POLL_SWEEP_BATCH_SIZE", Integer(1, ANY)),
    ("DW_NATIVE_POLL_SWEEP_INTERVAL_MS", Integer(1, ANY)),
    ("DW_OBSERVABILITY_CONTEXT_ENABLED", Flag),
    ("DW_OPERATOR_TOKEN", Checked),
    ("DW_QUERY_TASK_LEASE_TIMEOUT", Integer(1, ANY)),
    ("DW_QUERY_TASK_POLL_MAX_CONCURRENT", Integer(0, ANY)),
    ("DW_QUERY_TASK_POLL_TIMEOUT", Integer(1, ANY)),
    ("DW_QUERY_TASK_TIMEOUT", Integer(0, ANY)),
    ("DW_QUERY_TASK_TTL_SECONDS", Integer(0, ANY)),
    ("DW_RUNTIME_CREDENTIALS_ENABLED", Flag),
    ("DW_RUST_EXPERIMENTAL", Flag),
    ("DW_RUST_MAINTENANCE_LOOP", Flag),
    ("DW_SERVER_ID", Text),
    ("DW_SERVER_KEY", Text),
    ("DW_STORAGE_ADMISSION_FILE", Text),
    ("DW_STORAGE_ADMISSION_MAX_AGE_SECONDS", Integer(0, ANY)),
    ("DW_STORAGE_ADMISSION_SOURCE", Text),
    ("DW_TRANSITION_RUN_SNAPSHOT", Flag),
    ("DW_TRUSTED_PROXIES", Checked),
    ("DW_UPDATE_VALIDATION_LEASE_TIMEOUT", Integer(1, ANY)),
    ("DW_UPDATE_VALIDATION_TIMEOUT", Integer(0, ANY)),
    ("DW_V2_CONTINUE_AS_NEW_EVENT_THRESHOLD", Integer(0, ANY)),
    ("DW_V2_CONTINUE_AS_NEW_FAN_OUT_THRESHOLD", Integer(0, ANY)),
    ("DW_V2_CONTINUE_AS_NEW_SIZE_BYTES_THRESHOLD", Integer(0, ANY)),
    ("DW_V2_HISTORY_EVENT_WARNING_THRESHOLD", Integer(0, ANY)),
    ("DW_V2_HISTORY_EXPORT_SIGNING_KEY", Text),
    ("DW_V2_HISTORY_EXPORT_SIGNING_KEY_ID", Text),
    ("DW_V2_HISTORY_FAN_OUT_WARNING_THRESHOLD", Integer(0, ANY)),
    ("DW_V2_HISTORY_SIZE_BYTES_WARNING_THRESHOLD", Integer(0, ANY)),
    ("DW_V2_LIMIT_HISTORY_TRANSACTION_BYTES", Integer(0, ANY)),
    ("DW_V2_LIMIT_HISTORY_TRANSACTION_ROWS", Integer(0, ANY)),
    ("DW_V2_LIMIT_HISTORY_TRANSACTION_SIZE", Integer(0, ANY)),
    ("DW_V2_LIMIT_MEMO_SIZE_BYTES", Integer(0, ANY)),
    ("DW_V2_LIMIT_PAYLOAD_SIZE_BYTES", Integer(0, ANY)),
    ("DW_V2_LIMIT_PENDING_ACTIVITIES", Integer(0, ANY)),
    ("DW_V2_LIMIT_PENDING_CHILDREN", Integer(0, ANY)),
    ("DW_V2_LIMIT_PENDING_SIGNALS", Integer(0, ANY)),
    ("DW_V2_LIMIT_PENDING_TIMERS", Integer(0, ANY)),
    ("DW_V2_LIMIT_PENDING_UPDATES", Integer(0, ANY)),
    ("DW_V2_MATCHING_ROLE_QUEUE_WAKE", Flag),
    ("DW_V2_TASK_REPAIR_LOOP_THROTTLE_SECONDS", Integer(0, ANY)),
    ("DW_V2_UPDATE_WAIT_COMPLETION_TIMEOUT_SECONDS", Integer(1, 60)),
    ("DW_V2_WORKFLOW_TASK_LOST_LEASE_ATTENTION_THRESHOLD", Integer(1, ANY)),
    ("DW_VIEWER_TOKEN", Checked),
    ("DW_WATERLINE_COOKIE_SECURE", Checked),
    ("DW_WATERLINE_ENABLED", Checked),
    ("DW_WATERLINE_ENV_COLOR", Checked),
    ("DW_WATERLINE_ENV_NAME", Checked),
    ("DW_WATERLINE_PATH", Checked),
    ("DW_WATERLINE_SESSION_IDLE_SECONDS", Checked),
    ("DW_WATERLINE_SESSION_TTL_SECONDS", Checked),
    ("DW_WORKER_HEARTBEAT_INTERVAL_SECONDS", Integer(1, 3600)),
    ("DW_WORKER_LONG_POLL_MAX_CONCURRENT", Integer(0, ANY)),
    ("DW_WORKER_LONG_POLL_RESERVED_HTTP_WORKERS", Integer(0, ANY)),
    ("DW_WORKER_POLL_TIMEOUT", Integer(0, ANY)),
    ("DW_WORKER_REGISTRATION_RETENTION_SECONDS", Integer(1, ANY)),
    ("DW_WORKER_STALE_AFTER_SECONDS", Integer(1, ANY)),
    ("DW_WORKER_TOKEN", Checked),
    ("DW_WORKFLOW_TASK_TIMEOUT", Integer(1, ANY)),
    ("DW_WORKFLOW_TURN_ENROLLMENT", Flag),
];

/// Set by this repository's own tests, never by a deployment.
const TEST_PREFIXES: [&str; 2] = ["DW_SCHEMA_TEST_", "DW_TEST_"];

fn kind(name: &str) -> Option<Kind> {
    SETTINGS.iter().find(|(setting, _)| *setting == name).map(|(_, kind)| *kind)
}

fn parse_flag(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_integer(value: &str, min: i64, max: i64) -> Option<i64> {
    value.parse().ok().filter(|number| (min..=max).contains(number))
}

/// What is wrong with a setting's value. It never repeats the value, which
/// may be a secret pasted into the wrong variable.
fn refusal(name: &str, kind: Kind, value: &str) -> Option<String> {
    match kind {
        Text | Checked => None,
        Flag => parse_flag(value).is_none().then(|| format!("{name} must be true or false")),
        Object => serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(value).is_err()
            .then(|| format!("{name} must be a JSON object")),
        Integer(min, max) => parse_integer(value, min, max).is_none().then(|| {
            if max == ANY {
                format!("{name} must be a whole number, at least {min}")
            } else {
                format!("{name} must be a whole number from {min} to {max}")
            }
        }),
    }
}

/// Checks the environment. `Err` says why the Server doesn't start; `Ok`
/// holds the warning about unknown `DW_*` names, if there are any. With
/// `DW_ENV_AUDIT_STRICT=true` that warning stops the start too.
pub fn check(environment: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Result<Option<String>, String> {
    let (mut refusals, mut unknown, mut strict) = (Vec::new(), Vec::new(), false);
    for (name, value) in environment {
        let Some(name) = name.to_str().filter(|name| name.starts_with("DW_")) else { continue };
        let Some(kind) = kind(name) else {
            if !TEST_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
                unknown.push(name.to_owned());
            }
            continue;
        };
        let Some(value) = value.to_str() else {
            refusals.push(format!("{name} must be UTF-8 text"));
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        strict |= name == "DW_ENV_AUDIT_STRICT" && parse_flag(value) == Some(true);
        refusals.extend(refusal(name, kind, value));
    }
    refusals.sort_unstable();
    unknown.sort_unstable();
    let warning = (!unknown.is_empty()).then(|| format!("Unknown settings, which have no effect: {}", unknown.join(", ")));
    if strict {
        refusals.extend(warning.clone());
    }
    if refusals.is_empty() { Ok(warning) } else { Err(refusals.join("; ")) }
}

/// A setting's text without surrounding space, or `None` when it is unset or
/// blank.
pub fn text(name: &str) -> Option<String> {
    debug_assert!(kind(name).is_some(), "{name} is missing from SETTINGS");
    env::var(name).ok().map(|value| value.trim().to_owned()).filter(|value| !value.is_empty())
}

/// A flag, or `None` when it is unset.
pub fn optional_flag(name: &str) -> Option<bool> {
    debug_assert_eq!(kind(name), Some(Flag), "{name}");
    text(name).and_then(|value| parse_flag(&value))
}

/// A flag, or `default` when it is unset.
pub fn flag(name: &str, default: bool) -> bool {
    optional_flag(name).unwrap_or(default)
}

/// A whole number, or `None` when it is unset.
pub fn integer(name: &str) -> Option<i64> {
    let Some(Integer(min, max)) = kind(name) else {
        debug_assert!(false, "{name} is not a number in SETTINGS");
        return None;
    };
    text(name).and_then(|value| parse_integer(&value, min, max))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn checked(values: &[(&str, &str)]) -> Result<Option<String>, String> {
        check(values.iter().map(|(name, value)| ((*name).into(), (*value).into())))
    }

    #[test]
    fn values_of_another_kind_refuse_the_start_without_repeating_them() {
        assert_eq!(checked(&[("DW_AUTH_TOKEN", "secret"), ("DW_COMPRESSION_ENABLED", "Off"), ("DW_HISTORY_RETENTION_DAYS", " 365 "),
            ("DW_WORKER_POLL_TIMEOUT", ""), ("PATH", "/bin")]), Ok(None));
        for (name, value, refusal) in [
            ("DW_COMPRESSION_ENABLED", "s3cret", "DW_COMPRESSION_ENABLED must be true or false"),
            ("DW_HISTORY_RETENTION_DAYS", "366", "DW_HISTORY_RETENTION_DAYS must be a whole number from 1 to 365"),
            ("DW_HISTORY_RETENTION_DAYS", "30.5", "DW_HISTORY_RETENTION_DAYS must be a whole number from 1 to 365"),
            ("DW_WORKER_POLL_TIMEOUT", "-1", "DW_WORKER_POLL_TIMEOUT must be a whole number, at least 0"),
            ("DW_EXTERNAL_PAYLOAD_NAMESPACE_OVERRIDES", "[]", "DW_EXTERNAL_PAYLOAD_NAMESPACE_OVERRIDES must be a JSON object"),
            ("DW_WORKER_POLL_TIMEOUT", "30s", "DW_WORKER_POLL_TIMEOUT must be a whole number, at least 0"),
        ] {
            assert_eq!(checked(&[(name, value)]), Err(refusal.to_owned()), "{value}");
        }
        assert_eq!(checked(&[("DW_WORKER_POLL_TIMEOUT", "x"), ("DW_HTTP_ACCESS_LOG", "x")]).unwrap_err(),
            "DW_HTTP_ACCESS_LOG must be true or false; DW_WORKER_POLL_TIMEOUT must be a whole number, at least 0");
    }

    #[cfg(unix)]
    #[test]
    fn a_value_that_is_not_text_refuses_the_start() {
        use std::os::unix::ffi::OsStringExt;
        let value = std::ffi::OsString::from_vec(b"tok\xffen".to_vec());
        assert_eq!(check([("DW_AUTH_TOKEN".into(), value)].into_iter()), Err("DW_AUTH_TOKEN must be UTF-8 text".into()));
    }

    #[test]
    fn unknown_names_warn_and_strict_mode_refuses_them() {
        let typo = [("DW_AUTH_TOKN", "x"), ("DW_TEST_POSTGRES_URL", "x"), ("DW_WORKER_TOKENS", "x")];
        let warning = "Unknown settings, which have no effect: DW_AUTH_TOKN, DW_WORKER_TOKENS";
        assert_eq!(checked(&typo), Ok(Some(warning.into())));
        let strict = |value| [&typo[..], &[("DW_ENV_AUDIT_STRICT", value)]].concat();
        assert_eq!(checked(&strict("0")), Ok(Some(warning.into())));
        assert_eq!(checked(&strict("1")), Err(warning.into()));
    }

    /// The names in `text` between double quotes or backticks.
    fn names(text: &str, quote: char) -> BTreeSet<&str> {
        text.split(quote)
            .filter(|name| name.starts_with("DW_") && name.bytes().all(|byte| matches!(byte, b'A'..=b'Z' | b'0'..=b'9' | b'_')))
            .collect()
    }

    /// Every name the source reads is a setting, and every setting is read.
    #[test]
    fn the_list_holds_exactly_the_names_the_server_reads() {
        fn visit(dir: &std::path::Path, sources: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, sources);
                } else if path.extension().is_some_and(|extension| extension == "rs") && !path.ends_with("settings.rs") {
                    sources.push(std::fs::read_to_string(path).unwrap());
                }
            }
        }
        let mut sources = Vec::new();
        visit(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")), &mut sources);
        let read: BTreeSet<&str> = sources.iter().flat_map(|source| names(source, '"')).collect();
        let listed: BTreeSet<&str> = SETTINGS.iter().map(|(name, _)| *name).collect();
        assert_eq!(listed.len(), SETTINGS.len(), "a setting is listed twice");
        // Read by the build or by tests only.
        let others = ["DW_JSON_TEXT_TIMING_ROWS", "DW_NATIVE_CODEC_PROOF_FIXTURE", "DW_PROP_CASES", "DW_PROP_SEED",
            "DW_SERVER_VERSION", "DW_V2_STACK_BUDGET_CHILD", "DW_WATERLINE_UI_DIST"];
        let unlisted: Vec<_> = read.difference(&listed)
            .filter(|name| !others.contains(name) && !TEST_PREFIXES.iter().any(|prefix| name.starts_with(prefix))).collect();
        assert!(unlisted.is_empty(), "read but not in SETTINGS: {unlisted:?}");
        let unread: Vec<_> = listed.difference(&read).filter(|name| **name != "DW_ENV_AUDIT_STRICT").collect();
        assert!(unread.is_empty(), "in SETTINGS but never read: {unread:?}");
    }

    /// Settings of a development build, or that the image sets itself.
    const UNDOCUMENTED: [&str; 2] = ["DW_RUST_EXPERIMENTAL", "DW_RUST_MAINTENANCE_LOOP"];

    /// `docs/server-reference.md` has a row for each setting, and only those.
    #[test]
    fn the_server_reference_describes_every_setting() {
        let reference = include_str!("../docs/server-reference.md");
        let start = reference.find("#### Environment variable reference").unwrap();
        let rows: BTreeSet<&str> = reference[start..].lines().filter(|line| line.starts_with("| `DW_"))
            .flat_map(|line| names(line.split(" | ").next().unwrap(), '`')).collect();
        let listed: BTreeSet<&str> = SETTINGS.iter().map(|(name, _)| *name).filter(|name| !UNDOCUMENTED.contains(name)).collect();
        assert_eq!(listed.difference(&rows).collect::<Vec<_>>(), Vec::<&&str>::new(), "without a row");
        assert_eq!(rows.difference(&listed).collect::<Vec<_>>(), Vec::<&&str>::new(), "not a setting");
    }
}
