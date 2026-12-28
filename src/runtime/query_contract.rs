//! A declared query's arguments, positional or named, matched to its durable
//! parameter contract. The broker sends the worker the normalized positional
//! list and refuses the query with every violation it finds.
use crate::codec::OrderedValue as Value;
use serde_json::{Map, Value as Json};

/// A query's decoded arguments: a list, or a map of named arguments.
#[derive(Clone)]
pub(super) enum Arguments {
    Positional(Vec<Value>),
    Named(Vec<(String, Value)>),
}

impl Arguments {
    pub(super) fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Array(values) => Some(Self::Positional(values)),
            Value::Map(entries) => Some(Self::Named(entries)),
            _ => None,
        }
    }
}

/// The validated arguments, or the violations by argument name.
pub(super) type Validated = Result<Vec<Value>, Vec<(String, Vec<String>)>>;

/// `validatedArgumentsForRun` for a run whose durable contract may hold this
/// query's parameter contract. A native server never loads a workflow class,
/// so a query without one takes a list as given and refuses named arguments.
pub(super) fn validate(contract: Option<&Json>, query: &str, arguments: Arguments) -> Validated {
    let Some(contract) = contract else {
        return match arguments {
            Arguments::Positional(values) => Ok(values),
            Arguments::Named(_) => Err(vec![("arguments".to_owned(),
                vec!["Named arguments require a durable or loadable workflow query contract.".to_owned()])]),
        };
    };
    let parameters = contract["parameters"].as_array().cloned().unwrap_or_default();
    let mut errors = Errors::default();
    let normalized = match arguments {
        Arguments::Positional(values) => positional(&parameters, query, &values, &mut errors),
        Arguments::Named(entries) => named(&parameters, &entries, &mut errors),
    };
    errors.into_result(normalized)
}

/// `normalizePositionalArguments`.
fn positional(parameters: &[Json], query: &str, values: &[Value], errors: &mut Errors) -> Vec<Value> {
    let mut normalized = Vec::new();
    let mut consumed = 0;
    for parameter in parameters {
        let take = if parameter["variadic"] == true { values.len() - consumed } else { usize::from(consumed < values.len()) };
        if take > 0 {
            for value in &values[consumed..consumed + take] {
                errors.check(parameter, value);
                normalized.push(value.clone());
            }
            consumed += take;
        } else if parameter["variadic"] != true {
            missing(parameter, &mut normalized, errors);
        }
    }
    if consumed < values.len() {
        errors.push("arguments", format!("Too many arguments were provided for query [{query}]."));
    }
    normalized
}

/// `normalizeNamedArguments`.
fn named(parameters: &[Json], entries: &[(String, Value)], errors: &mut Errors) -> Vec<Value> {
    let mut normalized = Vec::new();
    let value_of = |name: &str| entries.iter().find(|(key, _)| key == name).map(|(_, value)| value);
    for parameter in parameters {
        let name = parameter["name"].as_str().unwrap_or_default();
        match (value_of(name), parameter["variadic"] == true) {
            (Some(value), true) => {
                for value in spread(value) {
                    errors.check(parameter, value);
                    normalized.push(value.clone());
                }
            }
            (Some(value), false) => {
                errors.check(parameter, value);
                normalized.push(value.clone());
            }
            (None, true) => {}
            (None, false) => missing(parameter, &mut normalized, errors),
        }
    }
    for (key, _) in entries {
        if !parameters.iter().any(|parameter| parameter["name"] == key.as_str()) {
            errors.push(key, format!("Unknown argument [{key}]."));
        }
    }
    normalized
}

/// A variadic named value spreads a list's or a map's values; any other value
/// is one argument.
fn spread(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(values) => values.iter().collect(),
        Value::Map(values) => values.iter().map(|(_, value)| value).collect(),
        value => vec![value],
    }
}

/// A missing argument takes its default, or is reported if required.
fn missing(parameter: &Json, normalized: &mut Vec<Value>, errors: &mut Errors) {
    if parameter["default_available"] == true {
        normalized.push(from_json(&parameter["default"]));
    } else if parameter["required"] == true {
        errors.required(parameter);
    }
}

/// The violations by argument name, in the order they were found.
#[derive(Default)]
struct Errors {
    found: Vec<(String, Vec<String>)>,
}

impl Errors {
    fn push(&mut self, key: &str, message: String) {
        match self.found.iter_mut().find(|(name, _)| name == key) {
            Some((_, messages)) => messages.push(message),
            None => self.found.push((key.to_owned(), vec![message])),
        }
    }

    fn required(&mut self, parameter: &Json) {
        let name = parameter["name"].as_str().unwrap_or_default();
        self.push(name, format!("The {name} argument is required."));
    }

    /// `appendParameterValidationErrors`.
    fn check(&mut self, parameter: &Json, value: &Value) {
        let name = parameter["name"].as_str().unwrap_or("argument");
        if let Some(message) = parameter_error(parameter, name, value) {
            self.push(name, message);
        }
    }

    fn into_result(self, normalized: Vec<Value>) -> Validated {
        if self.found.is_empty() { Ok(normalized) } else { Err(self.found) }
    }
}

/// `validationErrorsForParameterValue`.
fn parameter_error(parameter: &Json, name: &str, value: &Value) -> Option<String> {
    let declared = parameter["type"].as_str().map(str::trim);
    if matches!(value, Value::Null) {
        let allows = match parameter["allows_null"].as_bool() {
            Some(allows) => allows,
            None => declared.is_none_or(|kind| {
                kind.is_empty() || kind.starts_with('?') || split(kind, '|').iter().any(|part| *part == "null")
            }),
        };
        return (!allows).then(|| format!("The {name} argument cannot be null."));
    }
    let kind = declared.filter(|kind| !kind.is_empty() && *kind != "mixed")?;
    (!matches_type(value, kind)).then(|| format!("The {name} argument must be of type {kind}."))
}

/// `splitDeclaredType`: the parts of a union or intersection, outside
/// parentheses.
pub(super) fn split(kind: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (index, character) in kind.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if character == delimiter && depth == 0 => {
                parts.push(kind[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(kind[start..].trim());
    parts.into_iter().filter(|part| !part.is_empty()).collect()
}

/// Value shape for matching against a declared parameter type string.
#[derive(Clone, Copy)]
pub(super) enum ValueKind {
    Null,
    Bool(bool),
    Int,
    Float,
    String,
    Bytes,
    Array,
    Map,
}

impl ValueKind {
    fn of_ordered(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Boolean(flag) => Self::Bool(*flag),
            Value::Long(_) => Self::Int,
            Value::Double(_) => Self::Float,
            Value::String(_) => Self::String,
            Value::Bytes(_) => Self::Bytes,
            Value::Array(_) => Self::Array,
            Value::Map(_) => Self::Map,
        }
    }

    pub(super) fn of_value(value: &crate::codec::Value) -> Self {
        use crate::codec::Value as Payload;
        match value {
            Payload::Null => Self::Null,
            Payload::Boolean(flag) => Self::Bool(*flag),
            Payload::Long(_) => Self::Int,
            Payload::Double(_) => Self::Float,
            Payload::String(_) => Self::String,
            Payload::Bytes(_) => Self::Bytes,
            Payload::Array(_) => Self::Array,
            Payload::Map(_) => Self::Map,
        }
    }
}

/// Whether `value` matches a declared parameter type string. `allow_unknown`
/// controls whether an unrecognized type name passes unchecked (`true` for
/// signals and updates) or requires an object/bytes shape (`false` for queries).
pub(super) fn matches_declared_type(value: ValueKind, kind: &str, allow_unknown: bool) -> bool {
    let kind = kind.trim();
    if kind.is_empty() || kind == "mixed" {
        return true;
    }
    if let Some(inner) = kind.strip_prefix('?') {
        return matches!(value, ValueKind::Null) || matches_declared_type(value, inner, allow_unknown);
    }
    let union = split(kind, '|');
    if union.len() > 1 {
        return union.iter().any(|part| matches_declared_type(value, part, allow_unknown));
    }
    let intersection = split(kind, '&');
    if intersection.len() > 1 {
        return intersection.iter().all(|part| matches_declared_type(value, part, allow_unknown));
    }
    let kind = kind.trim_matches(|character: char| character == '(' || character == ')' || character.is_whitespace() || character == '\0');
    match kind {
        "" | "mixed" => true,
        "int" => matches!(value, ValueKind::Int),
        "float" => matches!(value, ValueKind::Float | ValueKind::Int),
        "string" => matches!(value, ValueKind::String),
        "bool" => matches!(value, ValueKind::Bool(_)),
        "array" | "iterable" => matches!(value, ValueKind::Array | ValueKind::Map),
        "scalar" => matches!(value, ValueKind::Int | ValueKind::Float | ValueKind::String | ValueKind::Bool(_)),
        "true" => matches!(value, ValueKind::Bool(true)),
        "false" => matches!(value, ValueKind::Bool(false)),
        "null" => matches!(value, ValueKind::Null),
        "never" | "void" | "callable" => false,
        // A named class or language-specific type: queries check object/bytes;
        // signals and updates leave unknown types unchecked (Server #2263).
        _ => allow_unknown || matches!(value, ValueKind::Bytes | ValueKind::Map),
    }
}

/// Whether a decoded value fits a declared PHP type. The PHP SDK gives a
/// handler bytes and some maps as objects, so a map is an array or an object.
fn matches_type(value: &Value, kind: &str) -> bool {
    matches_declared_type(ValueKind::of_ordered(value), kind, false)
}

/// A parameter's registered default as an Avro value.
fn from_json(value: &Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Boolean(*flag),
        Json::Number(number) => number.as_i64().map(Value::Long).unwrap_or_else(|| Value::Double(number.as_f64().unwrap_or_default())),
        Json::String(text) => Value::String(text.clone()),
        Json::Array(items) => Value::Array(items.iter().map(from_json).collect()),
        Json::Object(entries) => Value::Map(entries.iter().map(|(key, value)| (key.clone(), from_json(value))).collect()),
    }
}

/// The violations as the answer's `validation_errors`.
pub(super) fn errors_json(errors: &[(String, Vec<String>)]) -> Json {
    let mut object = Map::new();
    for (key, messages) in errors {
        object.insert(key.clone(), Json::from(messages.clone()));
    }
    Json::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn invalid(validated: Validated) -> Option<Vec<(String, Vec<String>)>> {
        validated.err()
    }

    #[test]
    fn a_registered_default_is_used_as_registered() {
        let filled = |default: Json| validate(Some(&json!({"name":"q","parameters":[{"name":"value","type":"mixed","required":false,
            "variadic":false,"default_available":true,"allows_null":false,"default":default}]})), "q", Arguments::Positional(vec![]));
        let map = |pairs: &[(&str, i64)]| Value::Map(pairs.iter().map(|(key, value)| ((*key).into(), Value::Long(*value))).collect());
        assert_eq!(filled(json!([1])), Ok(vec![Value::Array(vec![Value::Long(1)])]));
        assert_eq!(filled(json!({})), Ok(vec![map(&[])]));
        assert_eq!(filled(json!({"0":1,"1":2})), Ok(vec![map(&[("0", 1), ("1", 2)])]));
        // A map keeps its registered key order.
        assert_eq!(filled(json!({"z":20,"a":10})), Ok(vec![map(&[("z", 20), ("a", 10)])]));
    }

    fn state() -> Json {
        json!({"name":"state","parameters":[{"name":"prefix","type":"string","required":true,"variadic":false,
            "default_available":false,"allows_null":false}]})
    }

    fn named(pairs: &[(&str, Value)]) -> Arguments {
        Arguments::Named(pairs.iter().map(|(key, value)| ((*key).to_owned(), value.clone())).collect())
    }

    #[test]
    fn named_and_positional_arguments_normalize_to_the_contract_order() {
        assert_eq!(validate(Some(&state()), "state", named(&[("prefix", Value::String("ok".into()))])).ok(),
            Some(vec![Value::String("ok".into())]));
        assert_eq!(validate(Some(&state()), "state", Arguments::Positional(vec![Value::String("ok".into())])).ok(),
            Some(vec![Value::String("ok".into())]));
        let greet = json!({"name":"greet","parameters":[{"name":"prefix","type":"string","required":false,"variadic":false,
            "default_available":true,"default":"dflt","allows_null":false}]});
        assert_eq!(validate(Some(&greet), "greet", Arguments::Positional(vec![])).ok(), Some(vec![Value::String("dflt".into())]));
    }

    #[test]
    fn violations_carry_phps_messages() {
        let refused = |arguments| invalid(validate(Some(&state()), "state", arguments)).unwrap();
        assert_eq!(refused(named(&[("other", Value::String("x".into()))])), vec![
            ("prefix".to_owned(), vec!["The prefix argument is required.".to_owned()]),
            ("other".to_owned(), vec!["Unknown argument [other].".to_owned()])]);
        assert_eq!(refused(Arguments::Positional(vec![Value::Long(5)])),
            vec![("prefix".to_owned(), vec!["The prefix argument must be of type string.".to_owned()])]);
        assert_eq!(refused(Arguments::Positional(vec![Value::Null])),
            vec![("prefix".to_owned(), vec!["The prefix argument cannot be null.".to_owned()])]);
        assert_eq!(refused(Arguments::Positional(vec![Value::String("a".into()), Value::String("b".into())])),
            vec![("arguments".to_owned(), vec!["Too many arguments were provided for query [state].".to_owned()])]);
        assert_eq!(invalid(validate(None, "plain", named(&[("prefix", Value::Null)]))).unwrap(),
            vec![("arguments".to_owned(), vec!["Named arguments require a durable or loadable workflow query contract.".to_owned()])]);
    }

    #[test]
    fn declared_types_match_decoded_values() {
        for (kind, value, expected) in [
            ("?string", Value::Null, true), ("int|string", Value::String("x".into()), true), ("int|string", Value::Boolean(true), false),
            ("float", Value::Long(1), true), ("array", Value::Map(vec![]), true), ("scalar", Value::Array(vec![]), false),
            ("object", Value::Bytes(vec![1]), true), ("App\\Thing", Value::String("x".into()), false), ("true", Value::Boolean(false), false),
        ] {
            assert_eq!(matches_type(&value, kind), expected, "{kind}");
        }
    }

    #[test]
    fn variadics_take_the_rest_or_a_named_list() {
        let items = json!({"name":"items","parameters":[
            {"name":"first","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false},
            {"name":"rest","type":"int","required":false,"variadic":true,"default_available":false,"allows_null":false}]});
        let longs = |values: &[i64]| values.iter().map(|value| Value::Long(*value)).collect::<Vec<_>>();
        assert_eq!(validate(Some(&items), "items", Arguments::Positional(longs(&[1, 2, 3]))).ok(), Some(longs(&[1, 2, 3])));
        assert_eq!(validate(Some(&items), "items", Arguments::Positional(longs(&[1]))).ok(), Some(longs(&[1])));
        assert_eq!(validate(Some(&items), "items", named(&[("first", Value::Long(1)), ("rest", Value::Array(longs(&[2, 3])))])).ok(),
            Some(longs(&[1, 2, 3])));
        assert_eq!(invalid(validate(Some(&items), "items", Arguments::Positional(vec![Value::Long(1), Value::String("x".into())]))),
            Some(vec![("rest".to_owned(), vec!["The rest argument must be of type int.".to_owned()])]));
    }

    #[test]
    fn a_map_holds_named_arguments_whatever_its_keys_are() {
        for entries in [vec![], vec![("0".to_owned(), Value::Long(1))], vec![("prefix".to_owned(), Value::Long(1))]] {
            assert!(matches!(Arguments::from_value(Value::Map(entries)), Some(Arguments::Named(_))));
        }
        assert!(Arguments::from_value(Value::String("x".into())).is_none());
    }

    #[test]
    fn a_named_variadic_map_spreads_in_wire_order() {
        let items = json!({"name":"items","parameters":[{"name":"rest","type":"int","required":false,"variadic":true,
            "default_available":false,"allows_null":false}]});
        let rest = named(&[("rest", Value::Map(vec![("z".into(), Value::Long(20)), ("a".into(), Value::Long(10))]))]);
        assert_eq!(validate(Some(&items), "items", rest).ok(), Some(vec![Value::Long(20), Value::Long(10)]));
        assert!(!matches_type(&Value::Bytes(vec![1]), "callable"));
        assert!(!matches_type(&Value::Map(vec![]), "callable"));
    }
}
