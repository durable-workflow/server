//! The arguments of a signal, an update or a query, matched to the
//! parameters that the handler's declaration names. One rule for all three:
//! refuse what certainly doesn't fit, and leave the rest to the worker. A
//! query's worker also gets the normalized positional list, with the defaults
//! filled in; a signal and an update keep the arguments as they were sent.
use crate::codec::OrderedValue as Value;
use serde_json::{Map, Value as Json};

/// What a parameter's type can be compared with.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Null,
    Boolean(bool),
    Long,
    Double,
    Bytes,
    String,
    Array,
    Map,
}

trait Argument {
    fn shape(&self) -> Shape;
}

macro_rules! argument {
    ($value:ty) => {
        impl Argument for $value {
            fn shape(&self) -> Shape {
                match self {
                    Self::Null => Shape::Null,
                    Self::Boolean(flag) => Shape::Boolean(*flag),
                    Self::Long(_) => Shape::Long,
                    Self::Double(_) => Shape::Double,
                    Self::Bytes(_) => Shape::Bytes,
                    Self::String(_) => Shape::String,
                    Self::Array(_) => Shape::Array,
                    Self::Map(_) => Shape::Map,
                }
            }
        }
    };
}
argument!(crate::codec::Value);
argument!(Value);

/// The entry of `name` in one of a contract's lists, such as
/// `declared_signal_contracts`.
pub(super) fn handler<'a>(contract: &'a Json, field: &str, name: &str) -> Option<&'a Json> {
    contract[field].as_array()?.iter().find(|entry| entry["name"] == name)
}

/// Why a signal's or an update's arguments (`command`) don't fit, by argument
/// name. `None` if they fit, or if nothing is declared for the handler.
pub(super) fn violations(command: &str, handler: Option<&Json>, name: &str, values: &[crate::codec::Value]) -> Option<Json> {
    let mut errors = Errors::default();
    positional(handler?["parameters"].as_array()?, command, name, values, &mut errors);
    (!errors.found.is_empty()).then(|| errors_json(&errors.found))
}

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
        Arguments::Positional(mut values) => {
            let defaults = positional(&parameters, "query", query, &values, &mut errors);
            values.extend(defaults.into_iter().map(from_json));
            values
        }
        Arguments::Named(entries) => named(&parameters, &entries, &mut errors),
    };
    errors.into_result(normalized)
}

/// `normalizePositionalArguments`: checks the values in order, and returns the
/// defaults of the parameters that got none. Those are always the last ones.
fn positional<'a, V: Argument>(parameters: &'a [Json], command: &str, name: &str, values: &[V], errors: &mut Errors) -> Vec<&'a Json> {
    let mut defaults = Vec::new();
    let mut rest = values;
    for parameter in parameters {
        let variadic = parameter["variadic"] == true;
        let (taken, left) = rest.split_at(if variadic { rest.len() } else { rest.len().min(1) });
        rest = left;
        for value in taken {
            errors.check(parameter, value);
        }
        if taken.is_empty() && !variadic {
            defaults.extend(missing(parameter, errors));
        }
    }
    if !rest.is_empty() {
        errors.push("arguments", format!("Too many arguments were provided for {command} [{name}]."));
    }
    defaults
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
            (None, false) => normalized.extend(missing(parameter, errors).map(from_json)),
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
fn missing<'a>(parameter: &'a Json, errors: &mut Errors) -> Option<&'a Json> {
    if parameter["default_available"] == true {
        return Some(&parameter["default"]);
    }
    if parameter["required"] == true {
        errors.required(parameter);
    }
    None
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
    fn check(&mut self, parameter: &Json, value: &impl Argument) {
        let name = parameter["name"].as_str().unwrap_or("argument");
        if let Some(message) = parameter_error(parameter, name, value.shape()) {
            self.push(name, message);
        }
    }

    fn into_result(self, normalized: Vec<Value>) -> Validated {
        if self.found.is_empty() { Ok(normalized) } else { Err(self.found) }
    }
}

/// `validationErrorsForParameterValue`.
fn parameter_error(parameter: &Json, name: &str, value: Shape) -> Option<String> {
    let declared = parameter["type"].as_str().map(str::trim);
    if value == Shape::Null {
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
fn split(kind: &str, delimiter: char) -> Vec<&str> {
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

/// Whether a decoded value can fit a declared type. The PHP SDK gives a
/// handler bytes and some maps as objects, so a map is an array or an object.
/// Only a type that the Server knows refuses anything: a class, an enum or a
/// callable may take any value, and its worker decides.
fn matches_type(value: Shape, kind: &str) -> bool {
    let kind = kind.trim();
    if kind.is_empty() || kind == "mixed" {
        return true;
    }
    if let Some(inner) = kind.strip_prefix('?') {
        return value == Shape::Null || matches_type(value, inner);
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
        "int" => value == Shape::Long,
        "float" => matches!(value, Shape::Double | Shape::Long),
        "string" => value == Shape::String,
        "bool" => matches!(value, Shape::Boolean(_)),
        "array" | "iterable" => matches!(value, Shape::Array | Shape::Map),
        "scalar" => matches!(value, Shape::Long | Shape::Double | Shape::String | Shape::Boolean(_)),
        "object" => matches!(value, Shape::Bytes | Shape::Map),
        "true" => value == Shape::Boolean(true),
        "false" => value == Shape::Boolean(false),
        "null" => value == Shape::Null,
        _ => true,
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
            ("object", Value::Bytes(vec![1]), true), ("App\\Thing", Value::String("x".into()), true), ("App\\Level|int", Value::String("x".into()), true), ("true", Value::Boolean(false), false),
        ] {
            assert_eq!(matches_type(value.shape(), kind), expected, "{kind}");
        }
    }

    #[test]
    fn signals_and_updates_follow_the_same_rule() {
        use crate::codec::Value;
        let parameter = |kind: Json, required: bool, nullable: bool| json!({"name":"value","position":0,"type":kind,"required":required,
            "variadic":false,"default_available":!required,"default":null,"allows_null":nullable});
        let refused = |parameter: Json, values: &[Value]|
            violations("signal", Some(&json!({"name":"set","parameters":[parameter]})), "set", values).map(|errors| errors.to_string());
        let (long, text) = (Value::Long(5), Value::String("x".into()));
        for accepted in [json!("int"), json!("?int"), json!("int|null"), json!("int|string"), json!("App\\Level"), json!(null)] {
            assert_eq!(refused(parameter(accepted.clone(), false, true), std::slice::from_ref(&long)), None, "{accepted}");
            assert_eq!(refused(parameter(accepted.clone(), false, true), &[]), None, "{accepted}");
            assert_eq!(refused(parameter(accepted.clone(), true, true), &[Value::Null]), None, "{accepted}");
        }
        assert_eq!(refused(parameter(json!("?int"), false, true), &[text]).unwrap(), r#"{"value":["The value argument must be of type ?int."]}"#);
        assert_eq!(refused(parameter(json!("int"), true, false), &[]).unwrap(), r#"{"value":["The value argument is required."]}"#);
        assert_eq!(refused(parameter(json!("int"), false, false), &[Value::Null]).unwrap(), r#"{"value":["The value argument cannot be null."]}"#);
        assert_eq!(refused(parameter(json!("int"), false, false), &[long.clone(), long.clone()]).unwrap(),
            r#"{"arguments":["Too many arguments were provided for signal [set]."]}"#);
        assert_eq!(violations("update", None, "set", &[long]), None);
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
    }
}
