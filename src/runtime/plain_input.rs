//! A plain JSON value of the caller, such as an argument or a memo entry, as
//! the Avro value it is stored as. Objects keep their member names and their
//! order (`serde_json` with `preserve_order`), also when they are empty.
use crate::codec::OrderedValue;
use serde_json::Value;

pub(super) fn ordered(value: &Value) -> OrderedValue {
    match value {
        Value::Null => OrderedValue::Null,
        Value::Bool(flag) => OrderedValue::Boolean(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => OrderedValue::Long(integer),
            None => OrderedValue::Double(number.as_f64().unwrap_or(f64::MAX)),
        },
        Value::String(text) => OrderedValue::String(text.clone()),
        Value::Array(items) => OrderedValue::Array(items.iter().map(ordered).collect()),
        Value::Object(entries) => OrderedValue::Map(entries.iter().map(|(key, value)| (key.clone(), ordered(value))).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(entries: &[(&str, OrderedValue)]) -> OrderedValue {
        OrderedValue::Map(entries.iter().map(|(key, value)| ((*key).to_owned(), value.clone())).collect())
    }

    #[test]
    fn objects_keep_their_names_their_order_and_their_kind() {
        let string = |text: &str| OrderedValue::String(text.to_owned());
        assert_eq!(ordered(&json!({"zeta": 1, "alpha": {"yak": 2, "bee": 3}})),
            map(&[("zeta", OrderedValue::Long(1)), ("alpha", map(&[("yak", OrderedValue::Long(2)), ("bee", OrderedValue::Long(3))]))]));
        assert_eq!(ordered(&json!({"0": "a", "1": "b"})), map(&[("0", string("a")), ("1", string("b"))]));
        assert_eq!(ordered(&json!({"1": "a"})), map(&[("1", string("a"))]));
        assert_eq!(ordered(&json!({})), map(&[]));
        assert_eq!(ordered(&json!([" a ", "", 1.5, 18446744073709551615u64])),
            OrderedValue::Array(vec![string(" a "), string(""), OrderedValue::Double(1.5), OrderedValue::Double(18446744073709551615.0)]));
    }
}
