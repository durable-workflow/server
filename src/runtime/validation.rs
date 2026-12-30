//! The rules a request is checked with, and the answer when one fails.
//!
//! Every rule reads JSON's own types: `"5"` is a text and not a number,
//! `1` is not `true`, and an object is never a list. A `*` in a rule's name
//! covers each element of a list or each member of an object.
use super::{Result, RuntimeError};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::{Map, Value, json};

/// The characters removed from either end of a request's own text fields:
/// a fixed set rather than a changing Unicode whitespace predicate.
pub(super) fn trimmed(text: &str) -> &str {
    text.trim_matches(|ch| {
        matches!(ch,
            '\0' | '\t'..='\r' | ' ' | '\u{85}' | '\u{a0}' | '\u{ad}' |
            '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{1680}' |
            '\u{17b4}' | '\u{17b5}' | '\u{180e}' | '\u{2000}'..='\u{200f}' |
            '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' |
            '\u{2060}'..='\u{2065}' | '\u{206a}'..='\u{206f}' | '\u{2800}' |
            '\u{3000}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}' | '\u{1d159}' |
            '\u{1d173}'..='\u{1d17a}' | '\u{e0020}')
    })
}

/// The instant an ISO-8601 date or date-time names, in UTC by default:
///
/// `YYYY-MM-DD`, optionally followed by `T`, `t` or a space and
/// `HH:MM[:SS[.fraction]]`, optionally followed by an optional space and
/// `Z`, `z` or `±HH[[:]MM]`. Hour 24 and second 60 carry into the next day or
/// minute, a fraction keeps six digits, and the calendar date must exist.
pub(crate) fn instant(text: &str) -> Option<DateTime<Utc>> {
    let bytes = text.as_bytes();
    let number = |from: usize, width: usize| -> Option<i64> {
        let digits = bytes.get(from..from + width)?;
        digits
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| digits.iter().fold(0, |value, digit| value * 10 + i64::from(digit - b'0')))
    };
    let year = number(0, 4)?;
    let (month, day) = (number(5, 2)?, number(8, 2)?);
    if bytes[4] != b'-' || bytes[7] != b'-' || year == 0 {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year as i32, month as u32, day as u32)?;
    let midnight = date.and_hms_opt(0, 0, 0)?.and_utc();
    if bytes.len() == 10 {
        return Some(midnight);
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes.get(13) != Some(&b':') {
        return None;
    }
    let (hour, minute) = (number(11, 2)?, number(14, 2)?);
    if hour > 24 || minute > 59 {
        return None;
    }
    let mut at = 16;
    let mut second = 0;
    let mut micros = 0;
    if bytes.get(at) == Some(&b':') {
        second = number(at + 1, 2)?;
        if second > 60 {
            return None;
        }
        at += 3;
        if bytes.get(at) == Some(&b'.') {
            let digits = bytes[at + 1..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if !(1..=9).contains(&digits) {
                return None;
            }
            micros = bytes[at + 1..at + 1 + digits.min(6)]
                .iter()
                .fold(0, |value, digit| value * 10 + i64::from(digit - b'0'))
                * 10_i64.pow(6 - digits.min(6) as u32);
            at += 1 + digits;
        }
    }
    if bytes.get(at) == Some(&b' ') && at + 1 < bytes.len() {
        at += 1;
    }
    let offset = match bytes.get(at) {
        None => 0,
        Some(b'Z' | b'z') if at + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let hours = number(at + 1, 2)?;
            let rest = &bytes[at + 3..];
            let minutes = match rest {
                [] => 0,
                [b':', ..] if rest.len() == 3 => number(at + 4, 2)?,
                _ if rest.len() == 2 => number(at + 3, 2)?,
                _ => return None,
            };
            if hours > 23 || minutes > 59 {
                return None;
            }
            let seconds = hours * 3600 + minutes * 60;
            if *sign == b'-' { -seconds } else { seconds }
        }
        _ => return None,
    };
    let seconds = hour * 3600 + minute * 60 + second - offset;
    Some(midnight + Duration::seconds(seconds) + Duration::microseconds(micros))
}

/// The members of a request that hold the caller's own data.
const CALLER_DATA: [&str; 27] = ["input", "signal_input", "arguments", "result", "memo", "entries", "search_attributes",
    "attributes", "metadata", "labels", "payload", "details", "message", "stack_trace", "diagnostics", "runtime_diagnostics",
    "properties", "trace", "exception", "handler_binding", "retry_policy", "cancellation_policy", "idempotency_policy",
    "deadline_policy", "boundary_policy", "claims", "sdk_behavior_flags"];

/// The type and class of an error. A workflow may have seen them, so they stay
/// as sent, too, but a blank one is null.
const ERROR_NAMES: [&str; 2] = ["exception_type", "exception_class"];

/// The request's own fields, each text without surrounding space and an empty
/// one as null. The caller's own data stays as sent.
pub(crate) fn request_fields(value: Value) -> Value {
    match value {
        Value::String(text) => match trimmed(&text) {
            "" => Value::Null,
            text => json!(text),
        },
        Value::Array(items) => Value::Array(items.into_iter().map(request_fields).collect()),
        Value::Object(fields) => Value::Object(fields.into_iter().map(|(key, value)| {
            let value = match value {
                value if CALLER_DATA.contains(&key.as_str()) => value,
                value if ERROR_NAMES.contains(&key.as_str()) => error_name(value),
                Value::Object(failure) if key == "failure" => Value::Object(failure.into_iter().map(|(key, value)| {
                    let value = match key.as_str() {
                        "type" | "class" => error_name(value),
                        name if CALLER_DATA.contains(&name) => value,
                        _ => request_fields(value),
                    };
                    (key, value)
                }).collect()),
                value => request_fields(value),
            };
            (key, value)
        }).collect()),
        other => other,
    }
}

fn error_name(value: Value) -> Value {
    match value.as_str() {
        Some(name) if name.trim().is_empty() => Value::Null,
        Some(_) => value,
        None => request_fields(value),
    }
}

/// An object field's value. A PHP client writes an empty map as an empty list.
pub(super) fn object(value: Value) -> Value {
    if value.as_array().is_some_and(Vec::is_empty) { json!({}) } else { value }
}

/// The parameters of a query string under `rules`: each a text as
/// [`request_fields`] reads it, or a number or truth value where its rule asks
/// for one and the text is one.
pub(super) fn query_fields<'a>(query: impl IntoIterator<Item = (&'a str, &'a str)>, rules: &Rules) -> Value {
    let mut fields = Map::new();
    for (name, text) in query {
        let asks = |wanted: fn(&Rule) -> bool| rules.iter().any(|(rule, list)| *rule == name && list.iter().any(wanted));
        let text = trimmed(text);
        let value = match text {
            "" => Value::Null,
            _ if asks(|rule| matches!(rule, Rule::Integer)) => text.parse::<i64>().map_or_else(|_| json!(text), Value::from),
            "1" | "true" if asks(|rule| matches!(rule, Rule::Boolean)) => json!(true),
            "0" | "false" if asks(|rule| matches!(rule, Rule::Boolean)) => json!(false),
            _ => json!(text),
        };
        fields.insert(name.to_owned(), value);
    }
    Value::Object(fields)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Rule {
    /// Not null, and not an empty text, list or object.
    Required,
    /// In the request, even as null.
    Present,
    /// Null passes every other rule.
    Nullable,
    /// Checked only when it is in the request.
    Sometimes,
    /// Required when the named field is filled. A `*` in the name stands for
    /// the same element as in this rule's own name.
    RequiredWith(&'static str),
    /// Missing, null or empty.
    Prohibited,
    String,
    /// Some character that is not whitespace.
    NotBlank,
    Integer,
    Number,
    Boolean,
    List,
    /// An object. An empty list passes too, because a PHP client writes an
    /// empty map that way.
    Object,
    /// A list or an object, of the caller's own data.
    ListOrObject,
    /// An object with no other members than these.
    Members(&'static [&'static str]),
    /// An object with at least these members.
    RequiredMembers(&'static [&'static str]),
    /// A size floor: a number, or the length of a text or list.
    Min(i64),
    Max(i64),
    /// A size within both bounds, inclusive.
    Between(i64, i64),
    In(&'static [&'static str]),
    /// A time as [`instant`] reads it.
    Date,
    Pattern(fn(&str) -> bool),
    /// On `x.*`: no other element of the same list has the same value.
    Distinct,
}

pub(crate) type Rules = [(&'static str, &'static [Rule])];

/// Whether a field is filled, as [`Rule::Required`] asks.
pub(super) fn filled(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
        Some(_) => true,
    }
}

fn lookup<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(data, |value, key| match value {
        Value::Object(fields) => fields.get(key),
        Value::Array(items) => key.parse::<usize>().ok().and_then(|index| items.get(index)),
        _ => None,
    })
}

/// The fields a rule's name covers, in the request's order, each with its
/// value. A name without `*` always covers one field, present or not.
fn covered<'a>(value: Option<&'a Value>, name: &str, prefix: &str, out: &mut Vec<(String, Option<&'a Value>)>) {
    let (segment, rest) = name.split_once('.').map_or((name, None), |(segment, rest)| (segment, Some(rest)));
    let mut next = |key: &str, value: Option<&'a Value>| {
        let path = if prefix.is_empty() { key.to_owned() } else { format!("{prefix}.{key}") };
        match rest {
            Some(rest) => covered(value, rest, &path, out),
            None => out.push((path, value)),
        }
    };
    match value {
        Some(Value::Array(items)) if segment == "*" => {
            for (index, item) in items.iter().enumerate() {
                next(&index.to_string(), Some(item));
            }
        }
        Some(Value::Object(fields)) if segment == "*" => {
            for (key, item) in fields {
                next(key, Some(item));
            }
        }
        _ if segment == "*" => {}
        value => {
            let child = value.and_then(Value::as_object).and_then(|fields| fields.get(segment));
            if child.is_some() || !rest.is_some_and(|rest| rest.split('.').any(|segment| segment == "*")) {
                next(segment, child);
            }
        }
    }
}

/// `other`'s name for the element that `field` names: each `*` becomes the
/// key at the same place.
fn beside(other: &str, field: &str) -> String {
    let mut keys = field.split('.');
    other.split('.').map(|segment| {
        let key = keys.next();
        if segment == "*" { key.unwrap_or(segment) } else { segment }
    }).collect::<Vec<_>>().join(".")
}

/// A field as a message names it: an element as written, any other with
/// spaces for underscores.
fn display(field: &str, element: bool) -> String {
    if element { field.to_owned() } else { field.replace('_', " ") }
}

fn numeric(rules: &[Rule]) -> bool {
    rules.iter().any(|rule| matches!(rule, Rule::Integer | Rule::Number))
}

/// What [`Rule::Min`] and [`Rule::Max`] measure, or none for a value of
/// another type, which its type rule refuses.
fn size(value: &Value, rules: &[Rule]) -> Option<f64> {
    match value {
        Value::Number(number) if numeric(rules) => number.as_f64(),
        Value::String(text) if !numeric(rules) => Some(text.chars().count() as f64),
        Value::Array(items) => Some(items.len() as f64),
        Value::Object(fields) => Some(fields.len() as f64),
        _ => None,
    }
}

fn passes(rule: Rule, body: &Value, field: &str, value: Option<&Value>, rules: &[Rule]) -> bool {
    let within = |fits: &dyn Fn(f64) -> bool| value.and_then(|value| size(value, rules)).is_none_or(fits);
    let text = |fits: &dyn Fn(&str) -> bool| value.and_then(Value::as_str).is_none_or(fits);
    match rule {
        Rule::Required => filled(value),
        Rule::Present => value.is_some(),
        Rule::RequiredWith(other) => !filled(lookup(body, &beside(other, field))) || filled(value),
        Rule::Prohibited => !filled(value),
        Rule::Nullable | Rule::Sometimes => true,
        Rule::String => value.is_some_and(Value::is_string),
        Rule::Integer => value.is_some_and(|value| value.as_i64().is_some()),
        Rule::Number => value.is_some_and(Value::is_number),
        Rule::Boolean => value.is_some_and(Value::is_boolean),
        Rule::List => value.is_some_and(Value::is_array),
        Rule::Object => value.is_some_and(|value| value.is_object() || value.as_array().is_some_and(Vec::is_empty)),
        Rule::ListOrObject => value.is_some_and(|value| value.is_array() || value.is_object()),
        Rule::Members(names) => value.and_then(Value::as_object).is_some_and(|fields| fields.keys().all(|key| names.contains(&key.as_str()))),
        Rule::RequiredMembers(names) => value.and_then(Value::as_object).is_some_and(|fields| names.iter().all(|name| fields.contains_key(*name))),
        Rule::NotBlank => text(&|text| !text.trim().is_empty()),
        Rule::Pattern(matches) => text(&matches),
        Rule::In(allowed) => text(&|text| allowed.contains(&text)),
        Rule::Date => text(&|text| instant(text).is_some()),
        Rule::Min(least) => within(&|size| size >= least as f64),
        Rule::Max(most) => within(&|size| size <= most as f64),
        Rule::Between(least, most) => within(&|size| size >= least as f64 && size <= most as f64),
        Rule::Distinct => field.rsplit_once('.').and_then(|(list, _)| lookup(body, list)).and_then(Value::as_array)
            .is_none_or(|items| items.iter().filter(|item| Some(*item) == value).count() < 2),
    }
}

fn message(rule: Rule, field: &str, name: &str, element: bool, rules: &[Rule]) -> String {
    let unit = if numeric(rules) {
        ""
    } else if rules.iter().any(|rule| matches!(rule, Rule::List | Rule::Object | Rule::ListOrObject)) {
        " items"
    } else {
        " characters"
    };
    let have = if unit == " items" { "have" } else { "be" };
    match rule {
        Rule::Required => format!("The {name} field is required."),
        Rule::Present => format!("The {name} field must be present."),
        Rule::RequiredWith(other) => {
            format!("The {name} field is required when {} is present.", display(&beside(other, field), element))
        }
        Rule::Prohibited => format!("The {name} field is prohibited."),
        Rule::String => format!("The {name} field must be a string."),
        Rule::Integer => format!("The {name} field must be an integer."),
        Rule::Number => format!("The {name} field must be a number."),
        Rule::Boolean => format!("The {name} field must be true or false."),
        Rule::List => format!("The {name} field must be a list."),
        Rule::Object => format!("The {name} field must be an object."),
        Rule::ListOrObject => format!("The {name} field must be a list or an object."),
        Rule::Members(names) => format!("The {name} field must be an object with only: {}.", names.join(", ")),
        Rule::RequiredMembers(names) => format!("The {name} field must contain entries for: {}.", names.join(", ")),
        Rule::In(_) => format!("The selected {name} is invalid."),
        Rule::Min(least) if unit == " items" => format!("The {name} field must have at least {least} items."),
        Rule::Min(least) => format!("The {name} field must be at least {least}{unit}."),
        Rule::Max(most) if unit == " items" => format!("The {name} field must not have more than {most} items."),
        Rule::Max(most) => format!("The {name} field must not be greater than {most}{unit}."),
        Rule::Between(least, most) => format!("The {name} field must {have} between {least} and {most}{unit}."),
        Rule::NotBlank | Rule::Pattern(_) => format!("The {name} field format is invalid."),
        Rule::Date => format!("The {name} field must be a valid date."),
        Rule::Distinct => format!("The {name} field has a duplicate value."),
        Rule::Nullable | Rule::Sometimes => String::new(),
    }
}

/// A message of its own for a field's rule, in place of the general one.
pub(super) type Custom = fn(&str, Rule) -> Option<&'static str>;

/// One field's messages. A missing field or one of another type gets no
/// further ones.
fn field_errors(body: &Value, field: &str, value: Option<&Value>, element: bool, rules: &[Rule], custom: Custom) -> Vec<String> {
    let has = |wanted: fn(&Rule) -> bool| rules.iter().any(wanted);
    if value.is_none() && has(|rule| matches!(rule, Rule::Sometimes)) {
        return Vec::new();
    }
    let skipped = value.is_none() || value.is_some_and(Value::is_null) && has(|rule| matches!(rule, Rule::Nullable));
    let mut messages = Vec::new();
    for rule in rules {
        let presence = matches!(rule, Rule::Required | Rule::RequiredWith(_) | Rule::Present | Rule::Prohibited);
        let kind = matches!(rule, Rule::String | Rule::Integer | Rule::Number | Rule::Boolean | Rule::List | Rule::Object | Rule::ListOrObject);
        if !presence && skipped || passes(*rule, body, field, value, rules) {
            continue;
        }
        messages.push(custom(field, *rule)
            .map_or_else(|| message(*rule, field, &display(field, element), element, rules), str::to_owned));
        if presence || kind {
            break;
        }
    }
    messages
}

/// Every failing field and its messages: the named fields in the order of
/// the rules, then the elements of each `*` rule.
pub(crate) fn errors_with(body: &Value, rules: &Rules, custom: Custom) -> Vec<(String, Vec<String>)> {
    let mut errors = Vec::new();
    let mut fields = Vec::new();
    for elements in [false, true] {
        for (name, list) in rules.iter().filter(|(name, _)| name.contains('*') == elements) {
            covered(Some(body), name, "", &mut fields);
            for (field, value) in fields.drain(..) {
                let messages = field_errors(body, &field, value, elements, list, custom);
                if !messages.is_empty() {
                    errors.push((field, messages));
                }
            }
        }
    }
    errors
}

pub(crate) fn errors(body: &Value, rules: &Rules) -> Vec<(String, Vec<String>)> {
    errors_with(body, rules, |_, _| None)
}

/// Checks `body`, which [`request_fields`] has read.
pub(crate) fn validate(body: &Value, rules: &Rules) -> Result<()> {
    failure(errors(body, rules)).map_or(Ok(()), Err)
}

/// The body's fields that `rules` name, with whatever they hold.
pub(crate) fn validated(body: &Value, rules: &Rules) -> Value {
    let mut result = Map::new();
    for (name, _) in rules {
        let top = name.split('.').next().unwrap_or(name);
        if let Some(value) = body.get(top) {
            result.insert(top.to_owned(), value.clone());
        }
    }
    Value::Object(result)
}

/// The 422 answer: the first message with a count of the others, and every
/// field's messages under `errors` and `validation_errors`. None without a
/// message.
pub(crate) fn failure<F: Into<String>, M: Into<String>>(errors: Vec<(F, Vec<M>)>) -> Option<RuntimeError> {
    let errors: Vec<(String, Vec<String>)> = errors.into_iter()
        .map(|(field, messages)| (field.into(), messages.into_iter().map(Into::into).collect::<Vec<String>>()))
        .filter(|(_, messages)| !messages.is_empty())
        .collect();
    let mut message = errors.first()?.1.first()?.clone();
    match errors.iter().map(|(_, messages)| messages.len()).sum::<usize>() - 1 {
        0 => {}
        1 => message.push_str(" (and 1 more error)"),
        more => message.push_str(&format!(" (and {more} more errors)")),
    }
    let errors: Map<String, Value> = errors.into_iter().map(|(field, messages)| (field, json!(messages))).collect();
    Some(RuntimeError::Protocol {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        response: json!({"message":message,"reason":"validation_failed",
            "errors":errors.clone(),"validation_errors":errors}),
    })
}

/// The 422 answer for one field.
pub(crate) fn invalid(field: impl Into<String>, message: impl Into<String>) -> RuntimeError {
    failure(vec![(field, vec![message])]).expect("one message")
}

/// The most bytes an operation name may have: signal and update names are
/// stored in 255-character columns (Server #607).
pub(super) const MAX_OPERATION_NAME_BYTES: usize = 255;

/// The name of a signal, an update or a query: one to
/// [`MAX_OPERATION_NAME_BYTES`] bytes without ASCII control characters.
pub(super) fn operation_name(name: &str, kind: &str) -> Result<()> {
    let message = if name.is_empty() {
        format!("The {kind} name must not be empty.")
    } else if name.len() > MAX_OPERATION_NAME_BYTES {
        format!("The {kind} name exceeds the maximum length of {MAX_OPERATION_NAME_BYTES} bytes.")
    } else if name.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        format!("The {kind} name must not contain control characters.")
    } else {
        return Ok(());
    };
    Err(invalid(format!("{kind}_name"), message))
}

/// The levels of an envelope that is stored without being decoded: an activity's
/// result, the details of a heartbeat and a stream's item. `field` names it.
pub(super) fn payload_levels(field: &str, envelope: &Value) -> Result<()> {
    match envelope["blob"].as_str().filter(|_| envelope["codec"] == "avro") {
        Some(blob) => crate::codec::check_levels(blob).map_err(|error| invalid(format!("{field}.blob"), error.to_string())),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(body: Value, rules: &Rules) -> Value {
        json!(errors(&body, rules).into_iter().collect::<std::collections::BTreeMap<_, _>>())
    }

    #[test]
    fn a_value_has_the_type_its_rule_names() {
        for (rule, fits, others) in [
            (Rule::Integer, vec![json!(0), json!(-7), json!(i64::MAX)], vec![json!("7"), json!(7.0), json!(true), json!([7])]),
            (Rule::Number, vec![json!(1), json!(0.5)], vec![json!("0.5"), json!(false)]),
            (Rule::Boolean, vec![json!(true), json!(false)], vec![json!(1), json!(0), json!("true")]),
            (Rule::String, vec![json!("x")], vec![json!(1), json!(true)]),
            (Rule::List, vec![json!([]), json!([1])], vec![json!({}), json!({"0":1}), json!("x")]),
            (Rule::Object, vec![json!({}), json!([]), json!({"0":1})], vec![json!([1]), json!("x")]),
        ] {
            let rules: &'static [Rule] = Box::leak(vec![Rule::Nullable, rule].into_boxed_slice());
            for value in fits.into_iter().chain([Value::Null]) {
                assert_eq!(messages(json!({"a":value}), &[("a", rules)]), json!({}), "{rule:?} {value}");
            }
            for value in others {
                assert_eq!(errors(&json!({"a":value}), &[("a", rules)]).len(), 1, "{rule:?} {value}");
            }
        }
    }

    #[test]
    fn own_fields_are_trimmed_and_the_callers_data_is_not() {
        let data = json!({"a":" x ","b":"","c":{},"d":1.0});
        let read = request_fields(json!({"name":" n ","note":"  ","input":data,"items":[{"memo":data,"key":"\u{feff}k"}],"message":" m "}));
        assert_eq!(read, json!({"name":"n","note":null,"input":data,"items":[{"memo":data,"key":"k"}],"message":" m "}));
        assert_eq!([object(json!([])), object(json!([1])), object(json!({}))], [json!({}), json!([1]), json!({})]);
    }

    #[test]
    fn elements_are_named_and_checked_beside_their_own_fields() {
        let rules: &Rules = &[("list", &[Rule::Required, Rule::List]), ("list.*", &[Rule::Object]),
            ("list.*.id", &[Rule::RequiredWith("list.*.kind"), Rule::Max(2)]), ("keys.*", &[Rule::String, Rule::Distinct])];
        assert_eq!(messages(json!({"list":[{"kind":"k"},{"id":"abc"},5,{"kind":"k","id":"a"}],"keys":["a","b","a"]}), rules), json!({
            "list.0.id":["The list.0.id field is required when list.0.kind is present."],
            "list.1.id":["The list.1.id field must not be greater than 2 characters."],
            "list.2":["The list.2 field must be an object."],
            "keys.0":["The keys.0 field has a duplicate value."],"keys.2":["The keys.2 field has a duplicate value."]}));
        assert_eq!(messages(json!({}), rules), json!({"list":["The list field is required."]}));
    }

    #[test]
    fn a_query_string_is_read_by_its_rules() {
        let rules: &Rules = &[("limit", &[Rule::Nullable, Rule::Integer]), ("all", &[Rule::Nullable, Rule::Boolean]), ("name", &[Rule::String])];
        assert_eq!(query_fields([("limit", " 5 "), ("all", "1"), ("name", "1"), ("other", "2")], rules),
            json!({"limit":5,"all":true,"name":"1","other":"2"}));
        assert_eq!(query_fields([("limit", "1e2"), ("all", "yes"), ("name", " ")], rules), json!({"limit":"1e2","all":"yes","name":null}));
    }

    #[test]
    fn the_answer_counts_the_other_messages() {
        let Some(RuntimeError::Protocol { status, response }) = failure(vec![("a", vec!["One.", "Two."]), ("b", vec!["Three."])]) else { panic!() };
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response, json!({"message":"One. (and 2 more errors)","reason":"validation_failed",
            "errors":{"a":["One.","Two."],"b":["Three."]},"validation_errors":{"a":["One.","Two."],"b":["Three."]}}));
        assert!(failure(Vec::<(&str, Vec<&str>)>::new()).is_none());
    }
}
