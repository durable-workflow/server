use super::{Result, refuse};
use axum::http::StatusCode;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct ExternalPayloadConfig {
    pub max_bytes: u64,
    pub completion_max_bytes: Option<u64>,
    pub timeout: Duration,
    pub abandoned_seconds: i64,
    pub max_bytes_per_namespace: Value,
    pub max_objects_per_namespace: Value,
    pub hard_max_bytes_per_namespace: Value,
    pub hard_max_objects_per_namespace: Value,
    pub namespace_overrides: Value,
    /// Optional local storage root override used by multi-node tests to mount
    /// separate directories against one shared database policy (Server #2038).
    pub local_root_override: Option<std::path::PathBuf>,
    pub(super) workers: Arc<Semaphore>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Quota {
    pub(super) bytes: Option<i64>,
    pub(super) objects: Option<i64>,
}

impl Default for ExternalPayloadConfig {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            completion_max_bytes: None,
            timeout: Duration::from_secs(30),
            abandoned_seconds: 3600,
            max_bytes_per_namespace: Value::Null,
            max_objects_per_namespace: Value::Null,
            hard_max_bytes_per_namespace: Value::Null,
            hard_max_objects_per_namespace: Value::Null,
            namespace_overrides: serde_json::json!({}),
            local_root_override: None,
            workers: Arc::new(Semaphore::new(1)),
        }
    }
}

fn configuration_error() -> super::RuntimeError {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "external_payload_namespace_quota_unavailable",
    )
}

fn limit(value: &Value) -> Result<Option<i64>> {
    if value.is_null() || value == "" {
        return Ok(None);
    }
    if let Some(number) = value.as_i64().filter(|number| *number >= 0) {
        return Ok(Some(number));
    }
    if let Some(value) = value.as_str()
        && (value == "0" || !value.starts_with('0') && !value.is_empty())
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(number) = value.parse::<i64>()
    {
        return Ok(Some(number));
    }
    Err(configuration_error())
}

fn member<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key),
        Value::Array(items) => key
            .parse::<usize>()
            .ok()
            .filter(|index| index.to_string() == key)
            .and_then(|index| items.get(index)),
        _ => None,
    }
}

const OVERRIDES: &str = "DW_EXTERNAL_PAYLOAD_NAMESPACE_OVERRIDES";

/// The namespace quotas: unset, or a JSON object (Server #705).
fn namespace_overrides(configured: Option<&str>) -> Result<Value> {
    match configured.map_or(Ok(serde_json::json!({})), serde_json::from_str) {
        Ok(overrides @ Value::Object(_)) => Ok(overrides),
        _ => Err(configuration_error()),
    }
}

impl ExternalPayloadConfig {
    pub(super) fn from_env() -> Result<Self> {
        let default = Self::default();
        let positive = |name| crate::settings::integer(name).map(i64::unsigned_abs);
        let quota = |name| crate::settings::integer(name).map_or(Value::Null, Value::from);
        Ok(Self {
            max_bytes: positive("DW_EXTERNAL_PAYLOAD_MAX_BYTES").unwrap_or(default.max_bytes),
            completion_max_bytes: positive("DW_EXTERNAL_PAYLOAD_COMPLETION_MAX_BYTES"),
            timeout: positive("DW_EXTERNAL_PAYLOAD_REQUEST_TIMEOUT").map_or(default.timeout, Duration::from_secs),
            abandoned_seconds: crate::settings::integer("DW_EXTERNAL_PAYLOAD_UPLOAD_EXPIRY").unwrap_or(default.abandoned_seconds),
            max_bytes_per_namespace: quota("DW_EXTERNAL_PAYLOAD_MAX_BYTES_PER_NAMESPACE"),
            max_objects_per_namespace: quota("DW_EXTERNAL_PAYLOAD_MAX_OBJECTS_PER_NAMESPACE"),
            hard_max_bytes_per_namespace: quota("DW_EXTERNAL_PAYLOAD_HARD_MAX_BYTES_PER_NAMESPACE"),
            hard_max_objects_per_namespace: quota("DW_EXTERNAL_PAYLOAD_HARD_MAX_OBJECTS_PER_NAMESPACE"),
            namespace_overrides: namespace_overrides(crate::settings::text(OVERRIDES).as_deref())?,
            local_root_override: None,
            workers: default.workers,
        })
    }

    pub(super) fn quota(&self, namespace: &str) -> Result<Quota> {
        if !self.namespace_overrides.is_object() && !self.namespace_overrides.is_array() {
            return Err(configuration_error());
        }
        let selected = member(&self.namespace_overrides, namespace);
        if selected.is_some_and(|value| !value.is_object() && !value.is_array()) {
            return Err(configuration_error());
        }
        let effective =
            |field: &str, default: &Value, hard: &Value, absolute: i64| -> Result<Option<i64>> {
                let default = limit(default)?;
                let hard = limit(hard)?;
                let selected = selected
                    .and_then(|value| member(value, field))
                    .map(limit)
                    .transpose()?
                    .flatten();
                Ok(selected
                    .or(default)
                    .into_iter()
                    .chain(hard)
                    .min()
                    .map(|value| value.min(absolute)))
            };
        Ok(Quota {
            bytes: effective(
                "max_bytes",
                &self.max_bytes_per_namespace,
                &self.hard_max_bytes_per_namespace,
                1_125_899_906_842_624,
            )?,
            objects: effective(
                "max_objects",
                &self.max_objects_per_namespace,
                &self.hard_max_objects_per_namespace,
                100_000_000,
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quotas_keep_strict_php_types_default_override_and_hard_ceiling() {
        for value in [
            json!(null),
            json!(""),
            json!(0),
            json!("0"),
            json!(7),
            json!("17"),
        ] {
            assert!(limit(&value).is_ok());
        }
        for value in [
            json!(false),
            json!(true),
            json!(-1),
            json!(1.0),
            json!("01"),
            json!(" 1"),
            json!("+1"),
            json!("1.0"),
            json!("9223372036854775808"),
        ] {
            assert!(limit(&value).is_err(), "{value}");
        }
        let config = ExternalPayloadConfig {
            max_bytes_per_namespace: json!(10),
            hard_max_bytes_per_namespace: json!(8),
            max_objects_per_namespace: json!(3),
            namespace_overrides: json!({"other":{"max_bytes":5,"max_objects":null}}),
            ..Default::default()
        };
        assert_eq!(config.quota("default").unwrap().bytes, Some(8));
        assert_eq!(config.quota("other").unwrap().bytes, Some(5));
        assert_eq!(config.quota("other").unwrap().objects, Some(3));
        let config = ExternalPayloadConfig {
            namespace_overrides: json!({"other":null}),
            ..config
        };
        assert!(config.quota("other").is_err());
        assert!(config.quota("default").is_ok());
    }

    #[test]
    fn namespace_overrides_are_a_json_object() {
        assert_eq!(namespace_overrides(None).unwrap(), json!({}));
        assert_eq!(namespace_overrides(Some(r#"{"tenant":{"max_bytes":5}}"#)).unwrap(), json!({"tenant":{"max_bytes":5}}));
        for invalid in ["not json", "null", "[]", "7", r#""{}""#] {
            assert!(namespace_overrides(Some(invalid)).is_err(), "{invalid}");
        }
    }
}
