//! No NUL character in a name, a memo or another field (Server #2210).
//!
//! PostgreSQL's text can't keep one, so no database gets one, and a mistake
//! shows in development on SQLite, too.
//!
//! - **An error report** is taken as it is, and the history keeps it so. Only its
//!   columns get another text (`report_columns`).
//! - **A payload** may contain everything. The Server stores it encoded.
//! - **An imported history** keeps its events. Their checksum covers them.
//! - **Any other field** is refused with its name.
use serde_json::Value;

/// The members that hold payloads. An envelope, an object with a `codec`, can
/// also stand elsewhere.
const PAYLOADS: [&str; 4] = ["input", "signal_input", "arguments", "result"];

/// The members with which a worker reports an error or how an activity is doing.
const REPORTS: [&str; 13] = ["failure", "exception", "causes", "error", "message", "stack_trace", "trace", "exception_type",
    "exception_class", "details", "heartbeats", "diagnostics", "runtime_diagnostics"];

/// What an imported run holds of its errors besides: its events, the timeline
/// made from them, which isn't stored, and three more texts of a report.
const IMPORTED: [&str; 5] = ["history_events", "timeline", "failure_type", "trace_preview", "validation_errors"];

/// How many fields one answer names.
const NAMED: usize = 10;

/// Whether a body could have one. Valid JSON writes the character only like
/// this.
pub(super) fn possible(body: &[u8]) -> bool {
    std::str::from_utf8(body).is_ok_and(|text| text.contains("\\u0000"))
}

/// Whether a path or a query string has one.
pub(super) fn in_uri(uri: &axum::http::Uri) -> bool {
    uri.path_and_query().is_some_and(|text| text.as_str().contains("%00"))
}

/// The paths of the fields in a request to `route` that must not have a NUL and
/// have one.
pub(super) fn refused(body: &Value, route: &str) -> Vec<String> {
    let import = route.starts_with("/api/workflows/import/");
    let mut found = Found { import, reports: import || route.starts_with("/api/worker/"), refused: Vec::new() };
    found.visit(body, "");
    found.refused
}

struct Found {
    import: bool,
    /// Whether the route takes error reports.
    reports: bool,
    refused: Vec<String>,
}

impl Found {
    fn visit(&mut self, value: &Value, path: &str) {
        match value {
            Value::String(text) if text.contains('\0') => self.refuse(path),
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.visit(item, &join(path, &index.to_string()));
                }
            }
            Value::Object(fields) => {
                let envelope = fields.contains_key("codec");
                for (key, value) in fields {
                    let at = join(path, &key.replace('\0', "\\0"));
                    if key.contains('\0') {
                        self.refuse(&at);
                        continue;
                    }
                    let kept = PAYLOADS.contains(&key.as_str()) || envelope && key != "codec"
                        || self.reports && REPORTS.contains(&key.as_str()) || self.import && IMPORTED.contains(&key.as_str());
                    if !kept {
                        self.visit(value, &at);
                    }
                }
            }
            _ => {}
        }
    }

    fn refuse(&mut self, path: &str) {
        if self.refused.len() < NAMED {
            self.refused.push(path.to_owned());
        }
    }
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_owned() } else { format!("{path}.{name}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WORKER: &str = "/api/worker/workflow-tasks/t/complete";
    const IMPORT: &str = "/api/workflows/import/history";

    #[test]
    fn only_a_field_that_is_no_report_and_no_payload_is_refused() {
        let nul = "a\0b";
        let report = json!({"commands": [{"type": "record_local_activity", "activity_type": "a", "result": nul, "message": nul, "exception_type": nul,
            "attempts": [{"message": nul}], "failure": {"message": nul, "causes": [{"type": nul}], "details": {nul: [nul]}}}]});
        assert!(possible(report.to_string().as_bytes()) && refused(&report, WORKER).is_empty());
        let named = json!({"memo": {"k": nul, nul: 1}, "search_attributes": {"Color": ["x", "\0"]}, "reason": "\0"});
        for route in [WORKER, IMPORT, "/api/workflows"] {
            let mut fields = refused(&named, route);
            fields.sort();
            assert_eq!(fields, ["memo.a\\0b", "memo.k", "reason", "search_attributes.Color.1"]);
        }
        // Only a worker reports errors.
        assert_eq!(refused(&json!({"message": nul}), "/api/workflows"), ["message"]);
        let bundle = json!({"bundle": {"workflow": {"memo": nul}, "failures": [{"message": nul}], "history_events": [{"payload": {"memo": nul}}],
            "timeline": [{"summary": nul}], "updates": [{"validation_errors": {"value": [nul]}}]}});
        assert_eq!(refused(&bundle, IMPORT), ["bundle.workflow.memo"]);
    }

    #[test]
    fn a_payload_may_have_one() {
        for body in [json!({"input": ["a\0b"], "memo": {"k": "v"}}), json!({"entries": {"codec": "avro", "avro_json": {"k": "a\0b"}}}),
            json!({"memo": {"k": "written out: \\u0000"}})]
        {
            assert!(refused(&body, WORKER).is_empty(), "{body}");
        }
    }

    #[test]
    fn many_fields_are_not_all_named() {
        assert_eq!(refused(&json!({"items": vec!["\0"; 50]}), WORKER).len(), NAMED);
    }
}
