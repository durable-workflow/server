//! No NUL character in a stored text (Server #2210).
//!
//! PostgreSQL can't keep one: a text column refuses it, and a JSON column takes
//! it and then fails on every read. So no database gets one, and a mistake shows
//! in development on SQLite, too.
//!
//! - **A report about an error** always arrives. A NUL in it becomes the two
//!   characters `\0`, and a text that is too long is cut (`report_limits`).
//! - **Any other field** is refused with its name.
//! - **A payload** may contain everything. The Server stores it encoded.
use serde_json::Value;

/// The members that hold payloads. An envelope, an object with a `codec`, can
/// also stand elsewhere.
const PAYLOADS: [&str; 4] = ["input", "signal_input", "arguments", "result"];

/// The members that report an error or how an activity is doing.
const REPORTS: [&str; 13] = ["failure", "exception", "causes", "error", "message", "stack_trace", "trace", "exception_type",
    "exception_class", "details", "heartbeats", "diagnostics", "runtime_diagnostics"];

/// How many fields one answer names.
const NAMED: usize = 10;

/// Whether a body could have one. Valid JSON writes the character only like
/// this.
pub(super) fn possible(body: &[u8]) -> bool {
    std::str::from_utf8(body).is_ok_and(|text| text.contains("\\u0000"))
}

/// Cleans the reports in a request body, and cuts what is too long if `worker`
/// sent it. Another body may be an export, which stays as it is. Returns the new body if one changed.
/// The error is the paths of the other fields with a NUL.
pub(super) fn settle(mut value: Value, worker: bool) -> Result<Option<Vec<u8>>, Vec<String>> {
    let mut found = Found { worker, ..Found::default() };
    found.visit(&mut value, "", false);
    if !found.refused.is_empty() {
        return Err(found.refused);
    }
    Ok(if found.cleaned { serde_json::to_vec(&value).ok() } else { None })
}

/// Whether a path or a query string has one.
pub(super) fn in_uri(uri: &axum::http::Uri) -> bool {
    uri.path_and_query().is_some_and(|text| text.as_str().contains("%00"))
}

#[derive(Default)]
struct Found {
    worker: bool,
    cleaned: bool,
    refused: Vec<String>,
}

impl Found {
    fn visit(&mut self, value: &mut Value, path: &str, report: bool) {
        match value {
            Value::String(text) if !report => {
                if text.contains('\0') {
                    self.refuse(path);
                }
            }
            Value::String(text) => {
                let grew = text.contains('\0');
                if grew {
                    *text = text.replace('\0', "\\0");
                }
                let cut = if self.worker { super::report_limits::fit(path, text, grew) } else { None };
                self.cleaned |= grew || cut.is_some();
                if let Some(cut) = cut {
                    *text = cut;
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    self.visit(item, &join(path, &index.to_string()), report);
                }
            }
            Value::Object(fields) => {
                let envelope = fields.contains_key("codec");
                if report && fields.keys().any(|key| key.contains('\0')) {
                    *fields = std::mem::take(fields).into_iter().map(|(key, value)| (key.replace('\0', "\\0"), value)).collect();
                    self.cleaned = true;
                }
                for (key, value) in fields.iter_mut() {
                    let at = join(path, &key.replace('\0', "\\0"));
                    if key.contains('\0') {
                        self.refuse(&at);
                    } else if !(PAYLOADS.contains(&key.as_str()) || envelope && key != "codec") {
                        self.visit(value, &at, report || REPORTS.contains(&key.as_str()));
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

    fn settled(body: Value) -> Result<Option<Value>, Vec<String>> {
        assert_eq!(possible(body.to_string().as_bytes()), body.to_string().contains("u0000"));
        settle(body, true).map(|body| body.map(|body| serde_json::from_slice(&body).unwrap()))
    }

    #[test]
    fn a_report_is_cleaned_and_another_field_is_named() {
        let report = |text: &str| json!({"commands": [{"type": "record_local_activity", "activity_type": "a", "result": {"codec": "avro", "blob": "x"},
            "failure": {"message": text, "causes": [{"type": "T", "message": text}], "details": {text: [text]}}}]});
        assert_eq!(settled(report("a\0b")), Ok(Some(report("a\\0b"))));
        assert_eq!(settled(json!({"memo": {"k": "a\0b", "a\0b": 1}, "search_attributes": {"Color": ["x", "\0"]}, "reason": "\0"})),
            Err(vec!["memo.k".into(), "memo.a\\0b".into(), "search_attributes.Color.1".into(), "reason".into()]));
    }

    #[test]
    fn only_a_worker_s_report_is_cut() {
        let long = json!({"failure": {"message": "a".repeat(70_000)}, "input": ["a".repeat(70_000)]});
        assert_eq!(settle(long.clone(), false), Ok(None));
        let cut = settled(long.clone()).unwrap().unwrap();
        assert_eq!((cut["failure"]["message"].as_str().unwrap().len(), &cut["input"]), (62 * 1024, &long["input"]));
    }

    #[test]
    fn a_payload_and_an_ordinary_body_stay_as_they_are() {
        for body in [json!({"input": ["a\0b"], "memo": {"k": "v"}}), json!({"entries": {"codec": "avro", "avro_json": {"k": "a\0b"}}}),
            json!({"memo": {"k": "written out: \\u0000"}}), json!({"memo": {"k": "v"}})]
        {
            assert_eq!(settled(body.clone()), Ok(None), "{body}");
        }
    }

    #[test]
    fn many_fields_are_not_all_named() {
        assert_eq!(settled(json!({"items": vec!["\0"; 50]})).unwrap_err().len(), NAMED);
    }
}
