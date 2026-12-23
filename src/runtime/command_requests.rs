//! The request rules of signals and updates. Fields outside the rules are
//! ignored.
use super::validation::{Rule, Rules, query_fields, validate};
use super::{Result, refuse};
use axum::http::StatusCode;
use serde_json::Value;
use std::collections::HashMap;
use Rule::{Boolean, In, Integer, ListOrObject, Max, Min, Nullable, Pattern};

/// Whether a caller's request id stays out of the `dw-bridge:` namespace,
/// which bridge commands' identities own (Server #777). MySQL compares
/// request ids without regard to case, so neither does this.
pub(super) fn unreserved_request_id(request_id: &str) -> bool {
    !request_id.trim_start().get(..10).is_some_and(|prefix| prefix.eq_ignore_ascii_case("dw-bridge:"))
}

const SIGNAL_RULES: &Rules = &[
    ("input", &[Nullable, ListOrObject]),
    ("request_id", &[Nullable, Rule::String, Max(255), Pattern(unreserved_request_id)]),
    ("dry_run", &[Nullable, Boolean]),
];

/// `ControlPlaneRequestContract::UPDATE_WAIT_TIMEOUT_SECONDS_MAX`: the
/// longest completion wait an update caller may ask for (Server #775). A
/// longer request is refused before the update is admitted.
pub(super) const UPDATE_WAIT_TIMEOUT_SECONDS_MAX: i64 = crate::config_audit::UPDATE_WAIT_TIMEOUT_SECONDS_MAX;

const UPDATE_RULES: &Rules = &[
    ("input", &[Nullable, ListOrObject]),
    ("request_id", &[Nullable, Rule::String, Max(255), Pattern(unreserved_request_id)]),
    ("wait_for", &[Nullable, Rule::String, In(&["accepted", "completed"])]),
    ("wait_timeout_seconds", &[Nullable, Integer, Min(1), Max(UPDATE_WAIT_TIMEOUT_SECONDS_MAX)]),
];

/// A read of a retained update (#1131): only its wait. Other query fields,
/// such as `namespace`, belong to the route.
const UPDATE_READ_RULES: &Rules = &[
    ("wait_for", &[Nullable, Rule::String, In(&["accepted", "completed"])]),
    ("wait_timeout_seconds", &[Nullable, Integer, Min(1), Max(UPDATE_WAIT_TIMEOUT_SECONDS_MAX)]),
];

pub(super) fn signal(body: &Value) -> Result<()> {
    validate(body, SIGNAL_RULES)?;
    super::command_intent::refuse_reserved_key(body)?;
    // The Server can't preview a signal, so it refuses rather than send it.
    if body["dry_run"] == true {
        return Err(refuse(StatusCode::NOT_IMPLEMENTED, "signal_dry_run_unavailable"));
    }
    Ok(())
}

pub(super) fn update_read(query: &HashMap<String, String>) -> Result<Value> {
    let query = query_fields(query.iter().map(|(name, text)| (name.as_str(), text.as_str())), UPDATE_READ_RULES);
    validate(&query, UPDATE_READ_RULES)?;
    Ok(query)
}

pub(super) fn update(body: &Value) -> Result<()> {
    validate(body, UPDATE_RULES)?;
    // `rejectLegacyUpdateFields`.
    if body.get("wait_policy").is_some() {
        return Err(super::validation::invalid("wait_policy", "The wait_policy field is no longer supported. Use wait_for."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn errors(result: Result<()>) -> Value {
        match result {
            Err(super::super::RuntimeError::Protocol { response, .. }) => response["errors"].clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rules_name_each_field_and_ignore_other_fields() {
        assert!(signal(&json!({"input":[1],"request_id":"r","dry_run":false,"other":1})).is_ok());
        assert_eq!(
            errors(signal(&json!({"input":"x","request_id":7,"dry_run":"yes"}))),
            json!({"input":["The input field must be a list or an object."],"request_id":["The request id field must be a string."],
                "dry_run":["The dry run field must be true or false."]})
        );
        assert!(matches!(signal(&json!({"dry_run":true})), Err(super::super::RuntimeError::Refused { .. })));
        assert!(update(&json!({"wait_for":"accepted","wait_timeout_seconds":5,"other":1})).is_ok());
        assert_eq!(
            errors(update(&json!({"wait_for":"done","wait_timeout_seconds":0}))),
            json!({"wait_for":["The selected wait for is invalid."],
                "wait_timeout_seconds":["The wait timeout seconds field must be at least 1."]})
        );
        assert!(update(&json!({"wait_for":"completed","wait_timeout_seconds":UPDATE_WAIT_TIMEOUT_SECONDS_MAX})).is_ok());
        assert_eq!(
            errors(update(&json!({"wait_for":"completed","wait_timeout_seconds":UPDATE_WAIT_TIMEOUT_SECONDS_MAX + 1}))),
            json!({"wait_timeout_seconds":["The wait timeout seconds field must not be greater than 60."]})
        );
        for reserved in ["dw-bridge:v1:00", "DW-Bridge:anything", " dw-bridge:"] {
            let refused = json!({"request_id":["The request id field format is invalid."]});
            assert_eq!(errors(update(&json!({"request_id":reserved}))), refused, "{reserved}");
            assert_eq!(errors(signal(&json!({"request_id":reserved}))), refused, "{reserved}");
        }
        assert!(update(&json!({"request_id":"dw-bridge"})).is_ok());
        assert!(update(&json!({"request_id":"my-dw-bridge:key"})).is_ok());
        assert_eq!(
            errors(update(&json!({"wait_policy":"accepted"}))),
            json!({"wait_policy":["The wait_policy field is no longer supported. Use wait_for."]})
        );
    }
}
